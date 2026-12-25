#![allow(clippy::unwrap_used)]

use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request};
use falcon_db::ChunkRepo;
use falcon_media::fixtures::h265 as ps;
use falcon_media::{LiveFrameSink as _, Mp4SegmentMuxer, SegmentMuxer as _, StreamParameters};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

use super::vod::VOD_MAX_SPAN_SECONDS;
use super::*;
use crate::live::{LiveConfig, live_stream, testing};
use crate::test_helpers::Footage;
use falcon_core::RecordingId;
use jiff::Timestamp;

async fn fetch(app: &Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    let body = String::from_utf8_lossy(&body).into_owned();
    (parts.status, parts.headers, body)
}

/// Two recordings for one camera, their segments' starts two seconds apart
/// from `base`: `rec_a` has sequences 0 and 1 (at 0 s and 2 s), `rec_b` 0
/// and 1 (at 4 s and 6 s).
async fn vod_fixture() -> (
    CameraId,
    RecordingId,
    RecordingId,
    Timestamp,
    Arc<dyn ChunkRepo>,
    Router,
) {
    let footage = Footage::new().await;
    let (rec_a, rec_b) = (footage.recording().await, footage.recording().await);
    let base = Timestamp::now();
    for (rec, seq, offset) in [(rec_a, 0, 0), (rec_a, 1, 2), (rec_b, 0, 4), (rec_b, 1, 6)] {
        let at = base + jiff::SignedDuration::from_secs(offset);
        let body = format!("{rec}-{seq}");
        footage.segment(rec, seq, at, body.as_bytes()).await;
    }
    footage.init(rec_a, b"init-a").await;
    let registry = HlsRegistry::new(0);
    registry.register(Arc::new(HlsAssembler::new(
        footage.camera_id,
        footage.recorded(footage.camera_id),
    )));
    (
        footage.camera_id,
        rec_a,
        rec_b,
        base,
        Arc::new(falcon_db::SqlxChunkRepo::new(footage.pool)),
        registry.router(),
    )
}

/// Every URI in a playlist, resolved as a player would against `base`.
fn uris(base: &str, playlist: &str) -> Vec<String> {
    playlist
        .lines()
        .filter_map(|line| match line.split_once("URI=\"") {
            Some((_, rest)) => rest.split_once('"').map(|(uri, _)| uri),
            None => (!line.starts_with('#')).then_some(line),
        })
        .map(|uri| format!("{base}/{uri}"))
        .collect()
}

/// Every URI a recorded playlist names is one these routes serve, carries
/// the request's token, and may be cached by the viewer alone.
#[tokio::test]
async fn a_recorded_playlists_uris_resolve_with_the_token() {
    let (camera_id, rec_a, _, base, _, app) = vod_fixture().await;
    let end = base + jiff::SignedDuration::from_secs(4);
    let root = format!("/streams/{camera_id}");
    let (status, headers, playlist) = fetch(
        &app,
        &format!(
            "{root}/vod.m3u8?start={}&end={}&token=123.ab-_",
            rfc3339(base),
            rfc3339(end)
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/vnd.apple.mpegurl"
    );
    assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=60");
    let uris = uris(&root, &playlist);
    let expected = ["init.m4s", "segments/0.m4s", "segments/1.m4s"]
        .map(|file| format!("{root}/{file}?rec={rec_a}&token=123.ab-_"));
    assert_eq!(uris, expected);
    let mut bodies = Vec::new();
    for uri in uris {
        let (status, headers, body) = fetch(&app, &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert!(
            headers[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .starts_with("private")
        );
        bodies.push(body);
    }
    assert_eq!(
        bodies,
        [
            "init-a".to_owned(),
            format!("{rec_a}-0"),
            format!("{rec_a}-1")
        ]
    );
}

/// A segment or init segment that names no recording, or nothing at all,
/// is a 404.
#[tokio::test]
async fn recorded_media_without_a_recording_is_not_found() {
    let (camera_id, rec_a, .., app) = vod_fixture().await;
    let nobody = CameraId::new();
    for uri in [
        format!("{camera_id}/segments/0.m4s"),
        format!("{camera_id}/segments/0.m4s?rec=not-a-uuid"),
        format!("{camera_id}/segments/0.mp4?rec={rec_a}"),
        format!("{camera_id}/segments/9.m4s?rec={rec_a}"),
        format!("{camera_id}/init.m4s"),
        format!("{camera_id}/init.m4s?rec={}", RecordingId::new()),
        format!("{nobody}/segments/0.m4s?rec={rec_a}"),
        format!("{nobody}/init.m4s?rec={rec_a}"),
    ] {
        let (status, ..) = fetch(&app, &format!("/streams/{uri}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
}

/// A token is repeated only as plain URL characters: whatever else the
/// parameter holds cannot add a line or an attribute to the playlist.
#[test]
fn only_a_plain_token_is_repeated() {
    let playlist = "#EXT-X-MAP:URI=\"init\",X=1\nseg?rec=1\n";
    let sign = |token: &str| {
        let token = Token {
            token: Some(token.to_owned()),
        };
        token.sign(playlist.to_owned())
    };
    assert_eq!(
        sign("1.aB-_"),
        "#EXT-X-MAP:URI=\"init?token=1.aB-_\",X=1\nseg?rec=1&token=1.aB-_\n"
    );
    for hostile in ["", "a\nb", "a\"b", "a&b", "a#b", "a%0Ab"] {
        assert_eq!(sign(hostile), playlist);
    }
    assert_eq!(Token::default().sign(playlist.to_owned()), playlist);
}

/// A camera whose substream is live, with 1.2 s of video at 10 frames a
/// second in it, and whose main stream is not configured.
async fn live_fixture() -> (CameraId, HlsRegistry) {
    let footage = Footage::new().await;
    let config = LiveConfig {
        part: Some(Duration::from_millis(500)),
        on_demand: false,
    };
    let (stream, feed, mut muxer) = live_stream(footage.camera_id, StreamKind::Sub, config);
    feed.session_started(&testing::params());
    for i in 0..13 {
        feed.frame(&testing::video(i * 100, i == 0));
    }
    drop(feed);
    muxer.run(CancellationToken::new()).await;
    let registry = HlsRegistry::new(0);
    let recorded = footage.recorded(footage.camera_id);
    registry.register(Arc::new(
        HlsAssembler::new(footage.camera_id, recorded).with_live(StreamKind::Sub, stream),
    ));
    (footage.camera_id, registry)
}

/// A player that follows the live playlists from the master down, with one
/// token, gets every byte it needs, none of it cacheable.
#[tokio::test]
async fn a_live_streams_uris_resolve_with_the_token() {
    let (camera_id, registry) = live_fixture().await;
    tokio::time::pause();
    let app = registry.clone().router();
    let root = format!("/streams/{camera_id}/live/sub");
    let (status, headers, master) = fetch(&app, &format!("{root}/master.m3u8?token=1.a")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/vnd.apple.mpegurl"
    );
    let [playlist_uri] = uris(&root, &master).try_into().unwrap();
    let (status, headers, playlist) = fetch(&app, &playlist_uri).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    let mut media = uris(&root, &playlist);
    assert!(
        media.iter().all(|uri| uri.ends_with("?token=1.a")),
        "{media:?}"
    );
    // The hinted part has not been cut: its request is held, then a 404.
    let hinted = media.pop().unwrap();
    assert_eq!(fetch(&app, &hinted).await.0, StatusCode::NOT_FOUND);
    assert_eq!(media.len(), 3, "a map and two parts: {playlist}");
    for uri in &media {
        let (status, headers, body) = fetch(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert!(!body.is_empty());
    }

    for missing in [
        format!("/streams/{camera_id}/live/main/master.m3u8"),
        format!("/streams/{camera_id}/live/other/master.m3u8"),
        format!("/streams/{}/live/sub/master.m3u8", CameraId::new()),
        format!("{root}/init/0.mp4"),
        format!("{root}/segments/0.m4s"),
        format!("{root}/parts/0.m4s"),
        format!("{root}/parts/0.0.m4s"),
    ] {
        assert_eq!(
            fetch(&app, &missing).await.0,
            StatusCode::NOT_FOUND,
            "{missing}"
        );
    }

    assert!(registry.deregister(camera_id).is_some());
    assert!(registry.deregister(camera_id).is_none());
    assert_eq!(fetch(&app, &playlist_uri).await.0, StatusCode::NOT_FOUND);
}

/// Directives a playlist cannot meet are a 400, and media that never comes
/// is a 503 to retry, not a stale playlist (RFC 8216bis section 6.2.5.2).
#[tokio::test]
async fn a_reload_that_cannot_be_met_says_why() {
    let (camera_id, registry) = live_fixture().await;
    tokio::time::pause();
    let app = registry.router();
    let uri = format!("/streams/{camera_id}/live/sub/playlist.m3u8");
    for bad in [
        "_HLS_part=1",
        "_HLS_msn=99999999999",
        "_HLS_msn=x",
        "_HLS_msn=-1",
    ] {
        let (status, ..) = fetch(&app, &format!("{uri}?{bad}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let (_, _, playlist) = fetch(&app, &uri).await;
    let msn = testing::tag(&playlist, "#EXT-X-MEDIA-SEQUENCE:");
    let (status, headers, _) = fetch(&app, &format!("{uri}?_HLS_msn={msn}&_HLS_part=2")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[header::RETRY_AFTER], "1");
}

fn annexb(nal: &[u8]) -> Bytes {
    [&[0, 0, 0, 1], nal].concat().into()
}

/// `CODECS` is what the init segment says; a stream known to be HEVC whose
/// configuration does not parse falls back to HEVC, and only an unknown one
/// to H.264 (stream/hls.md D7).
#[tokio::test]
async fn the_master_playlist_names_the_codec_of_the_init_segment() {
    let hevc = |sps: &[u8]| StreamParameters {
        video_codec: Some(falcon_media::VideoCodec::H265),
        sps: vec![annexb(sps)],
        pps: vec![annexb(&ps::PPS)],
        vps: vec![annexb(&ps::VPS)],
        ..StreamParameters::default()
    };
    let muxer = Mp4SegmentMuxer::new();
    let parsed = muxer.init_segment(&hevc(&ps::SPS)).await.unwrap();
    assert!(master_playlist(&parsed).contains("BANDWIDTH=500000,CODECS=\"hvc1.1.6.L60.90\""));
    let unparsable = muxer.init_segment(&hevc(&[0x42, 0x01])).await.unwrap();
    assert!(master_playlist(&unparsable).contains("CODECS=\"hvc1.1.6.L93.B0\""));
    assert!(master_playlist(b"not an mp4").contains("BANDWIDTH=2000000,CODECS=\"avc1.42001f\""));
}

fn rfc3339(t: Timestamp) -> String {
    format!("{:.3}", t)
}

async fn get_vod(app: &Router, camera_id: CameraId, query: &str) -> (StatusCode, String) {
    let (status, _, body) = fetch(app, &format!("/streams/{camera_id}/vod.m3u8{query}")).await;
    (status, body)
}

/// The pinned VOD format across a recording switch: PLAYLIST-TYPE:VOD,
/// explicit `?rec=` on EVERY MAP (including the first), a discontinuity +
/// fresh MAP at the boundary, `(recording, sequence)` ordering, ENDLIST —
/// and no DISCONTINUITY-SEQUENCE (stream/hls.md "Time-range VOD
/// playlists"). Asserted byte-for-byte.
#[tokio::test]
async fn vod_playlist_across_recording_switch_is_pinned_format() {
    let (camera_id, rec_a, rec_b, base, _, app) = vod_fixture().await;
    let query = format!(
        "?start={}&end={}",
        rfc3339(base),
        rfc3339(base + jiff::SignedDuration::from_secs(60))
    );
    let (status, body) = get_vod(&app, camera_id, &query).await;
    assert_eq!(status, StatusCode::OK);
    let expected = format!(
        "#EXTM3U\n\
         #EXT-X-VERSION:6\n\
         #EXT-X-INDEPENDENT-SEGMENTS\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n\
         #EXT-X-TARGETDURATION:2\n\
         #EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-MAP:URI=\"init.m4s?rec={rec_a}\"\n\
         #EXTINF:2.000,\nsegments/0.m4s?rec={rec_a}\n\
         #EXTINF:2.000,\nsegments/1.m4s?rec={rec_a}\n\
         #EXT-X-DISCONTINUITY\n\
         #EXT-X-MAP:URI=\"init.m4s?rec={rec_b}\"\n\
         #EXTINF:2.000,\nsegments/0.m4s?rec={rec_b}\n\
         #EXTINF:2.000,\nsegments/1.m4s?rec={rec_b}\n\
         #EXT-X-ENDLIST\n"
    );
    assert_eq!(body, expected);
    assert!(!body.contains("#EXT-X-DISCONTINUITY-SEQUENCE"));
}

/// A range whose middle was retention-deleted yields a gap — the missing
/// time is simply absent from a 200 playlist, never an error
/// (stream/hls.md "Retention gaps are gaps, not errors").
#[tokio::test]
async fn vod_range_over_deleted_footage_yields_gap_not_error() {
    let (camera_id, rec_a, rec_b, base, chunks, app) = vod_fixture().await;
    // Retention deletes all of rec_a's chunks (the older recording).
    for seq in 0..2u64 {
        let key = format!("cameras/{camera_id}/segments/recording-{rec_a}/seg-{seq:08}.m4s");
        chunks.delete(&key).await.unwrap();
    }
    let query = format!(
        "?start={}&end={}",
        rfc3339(base),
        rfc3339(base + jiff::SignedDuration::from_secs(60))
    );
    let (status, body) = get_vod(&app, camera_id, &query).await;
    assert_eq!(status, StatusCode::OK);
    // Only rec_b remains; one recording group, no discontinuity, still a
    // complete VOD playlist.
    assert!(body.contains(&format!("#EXT-X-MAP:URI=\"init.m4s?rec={rec_b}\"\n")));
    assert!(!body.contains(&format!("rec={rec_a}")));
    assert_eq!(body.matches("#EXT-X-DISCONTINUITY\n").count(), 0);
    assert!(body.ends_with("#EXT-X-ENDLIST\n"));
}

/// A range with zero segments returns 200 with a well-formed empty VOD
/// playlist — headers plus ENDLIST, no MAP — while an unknown camera
/// stays a genuine 404.
#[tokio::test]
async fn vod_empty_range_is_200_with_empty_playlist_unknown_camera_404() {
    let (camera_id, _, _, base, _, app) = vod_fixture().await;
    // A range long before any footage.
    let query = format!(
        "?start={}&end={}",
        rfc3339(base - jiff::SignedDuration::from_secs(7200)),
        rfc3339(base - jiff::SignedDuration::from_secs(3600))
    );
    let (status, body) = get_vod(&app, camera_id, &query).await;
    assert_eq!(status, StatusCode::OK);
    let expected = "#EXTM3U\n\
         #EXT-X-VERSION:6\n\
         #EXT-X-INDEPENDENT-SEGMENTS\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n\
         #EXT-X-TARGETDURATION:1\n\
         #EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-ENDLIST\n";
    assert_eq!(body, expected);

    // Unknown camera → 404, distinct from the empty-range 200.
    let (status, _) = get_vod(&HlsRegistry::new(0).router(), CameraId::new(), &query).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The half-open `[start, end)` boundary: a segment starting exactly at
/// `end` is excluded; one starting exactly at `start` is included.
#[tokio::test]
async fn vod_range_is_half_open() {
    let (camera_id, rec_a, rec_b, base, _, app) = vod_fixture().await;
    // [base, base+4s): rec_a's two segments only — rec_b/0 starts exactly
    // at base+4s and must be excluded.
    let query = format!(
        "?start={}&end={}",
        rfc3339(base),
        rfc3339(base + jiff::SignedDuration::from_secs(4))
    );
    let (status, body) = get_vod(&app, camera_id, &query).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(&format!("segments/0.m4s?rec={rec_a}\n")));
    assert!(body.contains(&format!("segments/1.m4s?rec={rec_a}\n")));
    assert!(!body.contains(&format!("rec={rec_b}")));
}

/// A span above VOD_MAX_SPAN_SECONDS is a 400 with the pinned message;
/// exactly the maximum span is accepted (stream/hls.md "Maximum span").
#[tokio::test]
async fn vod_span_above_maximum_rejected_with_pinned_message() {
    let (camera_id, _, _, base, _, app) = vod_fixture().await;
    let query = format!(
        "?start={}&end={}",
        rfc3339(base),
        rfc3339(base + jiff::SignedDuration::from_secs(VOD_MAX_SPAN_SECONDS + 1))
    );
    let (status, body) = get_vod(&app, camera_id, &query).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, "vod range exceeds maximum span of 21600 seconds");

    // Exactly the maximum span is fine.
    let query = format!(
        "?start={}&end={}",
        rfc3339(base),
        rfc3339(base + jiff::SignedDuration::from_secs(VOD_MAX_SPAN_SECONDS))
    );
    let (status, _) = get_vod(&app, camera_id, &query).await;
    assert_eq!(status, StatusCode::OK);
}

/// Parameter validation: missing/unparseable start or end, and
/// start >= end, are 400s.
#[tokio::test]
async fn vod_rejects_missing_unparseable_or_inverted_ranges() {
    let (camera_id, _, _, base, _, app) = vod_fixture().await;
    // Missing params → axum query rejection (400).
    let (status, _) = get_vod(&app, camera_id, "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Unparseable start.
    let (status, _) = get_vod(
        &app,
        camera_id,
        &format!("?start=yesterday&end={}", rfc3339(base)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // start == end.
    let ts = rfc3339(base);
    let (status, body) = get_vod(&app, camera_id, &format!("?start={ts}&end={ts}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, "invalid range: start must be before end");
}
