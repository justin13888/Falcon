//! Export a range of stored footage as one progressive MP4, and as a
//! timelapse of it.
//!
//! ```text
//! cargo run -p falcon-live --example clip_export -- /tmp/clip.mp4
//! ffprobe /tmp/clip.mp4 /tmp/clip.mp4.timelapse.mp4
//! ```
//!
//! The recorder stores footage as fMP4 fragments appended to minute-long
//! chunks, each fragment indexed by its byte range (adr/0036). A clip is
//! made in two passes over them (adr/0042):
//!
//! 1. **Scan.** Every fragment overlapping the range is read once and only
//!    its sample table kept, which is enough to lay out `ftyp + moov` with
//!    every sample's final offset.
//! 2. **Read.** Any byte range of the file is then answered by re-reading
//!    only the fragment it falls in. Nothing is written to disk, and an
//!    HTTP download can resume with `Range`.
//!
//! A timelapse is an export job (adr/0071): the same two passes, keeping
//! only the keyframes and retiming them.
//!
//! The access units here are synthetic, so the file demuxes but a decoder
//! shows no picture.

#![allow(clippy::print_stdout)]

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use bytes::{BufMut as _, Bytes, BytesMut};
use falcon_core::{
    CameraId, CameraState, ClipBody, ClipExporter as _, ClipRange, SegmentId, Timelapse,
};
use falcon_db::{
    Camera, CameraRepo as _, Chunk, ChunkRepo as _, ChunkState, Pool, RecordingRepo as _, Segment,
    SegmentRepo as _, SqlxCameraRepo, SqlxChunkRepo, SqlxHoldRepo, SqlxRecordingRepo,
    SqlxSegmentRepo,
};
use falcon_live::{ExportQueue, Exporter, QueueLimits};
use falcon_media::{
    FrameKind, MediaFrame, Mp4SegmentMuxer, SegmentMuxer as _, StreamParameters, VideoCodec,
};
use falcon_storage::{ChunkStore, ContentType, OpendalStorage, Spool, StorageKey};
use jiff::{SignedDuration, Timestamp};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "clip.mp4".to_owned());

    // A database and an in-memory store, as a recorder would leave them.
    let pool = Pool::connect_in_memory_for_tests().await?;
    let camera = CameraId::new();
    let now = Timestamp::now();
    SqlxCameraRepo::new(pool.clone())
        .create(&Camera {
            id: camera,
            name: "front".into(),
            url: "synthetic://".into(),
            transport: "tcp".into(),
            state: CameraState::Healthy,
            state_detail: None,
            created_at: now,
            updated_at: now,
        })
        .await?;
    let media = Arc::new(ChunkStore::new(
        Arc::new(OpendalStorage::memory()?),
        Spool::memory(),
    ));
    let recordings = Arc::new(SqlxRecordingRepo::new(pool.clone()));
    let segments = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let chunks = Arc::new(SqlxChunkRepo::new(pool.clone()));

    // One recording: its init segment, then three 1 s fragments in a chunk.
    let start = now - SignedDuration::from_secs(60);
    let recording = recordings.start(camera, start).await?;
    let muxer = Mp4SegmentMuxer::new();
    let params = params();
    let init_key = format!("cameras/{camera}/init.m4s");
    media
        .put_object(
            &StorageKey::new(init_key.clone())?,
            camera,
            muxer.init_segment(&params).await?,
            ContentType::video_mp4(),
        )
        .await?;
    recordings.set_init_key(recording.id, &init_key).await?;
    let chunk_key = format!("cameras/{camera}/chunk-0.m4s");
    let key = StorageKey::new(chunk_key.clone())?;
    chunks
        .open(&Chunk {
            storage_key: chunk_key.clone(),
            recording_id: recording.id,
            camera_id: camera,
            started_at: start,
            ended_at: start,
            size_bytes: 0,
            state: ChunkState::Open,
            motion: false,
            tier: falcon_db::ChunkTier::Pending,
        })
        .await?;
    media.begin(&key).await?;
    for second in 0..3u32 {
        let fragment = muxer
            .build_segment(&params, &frames(second), Duration::from_secs(1))
            .await?;
        let range = media.append(&key, camera, fragment).await?;
        segments
            .insert(&Segment {
                id: SegmentId::new(),
                recording_id: recording.id,
                camera_id: camera,
                sequence: u64::from(second),
                started_at: start + SignedDuration::from_secs(i64::from(second)),
                duration_seconds: 1.0,
                size_bytes: range.len,
                storage_key: chunk_key.clone(),
                byte_offset: range.offset,
                content_type: "video/iso.segment".into(),
                is_keyframe_aligned: true,
            })
            .await?;
    }
    let size = media.seal(&key).await?;
    chunks
        .seal(&chunk_key, start + SignedDuration::from_secs(3), size, true)
        .await?;

    // Export the whole range inline.
    let exports = ExportQueue::new(
        Exporter::new(media, chunks, segments, recordings),
        Arc::new(SqlxHoldRepo::new(pool)),
        QueueLimits::default(),
    );
    let range = ClipRange {
        camera_id: camera,
        from: start,
        to: start + SignedDuration::from_secs(3),
    };
    save(&out, exports.clip(range).await?.as_ref()).await?;

    // The same range at twice the speed, through the job queue's worker.
    let twice = Timelapse::Speed(NonZeroU32::MIN.saturating_add(1));
    let job = exports.submit("example".into(), range, Some(twice)).await?;
    let worker = Arc::clone(&exports);
    worker.run(tokio::time::sleep(Duration::from_secs(1))).await;
    let timelapse = exports.download(job.id).ok_or("the job did not finish")?;
    save(&format!("{out}.timelapse.mp4"), timelapse.as_ref()).await
}

/// Write `clip` to the file `out`, read the way a download reads it.
async fn save(out: &str, clip: &dyn ClipBody) -> Result<(), Box<dyn std::error::Error>> {
    let mut file = Vec::with_capacity(usize::try_from(clip.len())?);
    while (file.len() as u64) < clip.len() {
        let first = file.len() as u64;
        file.extend_from_slice(&clip.read(first, clip.len() - 1).await?);
    }
    std::fs::write(out, &file)?;
    println!("wrote {out}: {} bytes, {}", file.len(), clip.filename());
    Ok(())
}

fn params() -> StreamParameters {
    StreamParameters {
        video_codec: Some(VideoCodec::H264),
        sps: vec![annexb(0x67, &[0x42, 0x00, 0x1f])],
        pps: vec![annexb(0x68, &[0xce, 0x3c, 0x80])],
        vps: Vec::new(),
        width: Some(1280),
        height: Some(720),
        framerate: Some(30.0),
        audio: None,
    }
}

/// Second `second`'s 30 frames, a keyframe first.
fn frames(second: u32) -> Vec<MediaFrame> {
    (0..30u32)
        .map(|i| {
            let pts = Duration::from_millis(u64::from(second * 1000 + i * 1000 / 30));
            MediaFrame {
                payload: annexb(if i == 0 { 0x65 } else { 0x41 }, &[0x88, 0x80, 0x40]),
                kind: FrameKind::Video(VideoCodec::H264),
                pts,
                dts: pts,
                is_keyframe: i == 0,
                received_at: Timestamp::now(),
            }
        })
        .collect()
}

/// One Annex-B NAL: a 4-byte start code, the header byte, then the body.
fn annexb(header: u8, body: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(5 + body.len());
    buf.put_u32(1);
    buf.put_u8(header);
    buf.put_slice(body);
    buf.freeze()
}
