//! The record stage: the main stream through the real recorder into a
//! throwaway chunk store, then every fragment read back and demuxed.
//!
//! The recorder, chunk writer, fMP4 muxer and fragment index are the
//! server's own (`falcon-record`, `falcon-storage`, `falcon-db`). Only
//! their surroundings are stand-ins: a SQLite database and a filesystem
//! store under a temporary directory that is deleted afterwards, a motion
//! gate that records everything, and no encryption.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use falcon_core::{BroadcastEventBus, CameraId, CameraState, DatabaseConfig};
use falcon_db::{Camera, Pool, Repositories};
use falcon_ingest::{CameraIngest, FrameStream, with_parameter_sets};
use falcon_media::{AlwaysRecord, Mp4SegmentMuxer, StreamParameters, VideoCodec, init_video_codec};
use falcon_record::{Recorder, RecorderConfig};
use falcon_storage::{ChunkStore, FragmentRange, OpendalStorage, Spool, StorageKey};
use falcon_vision::SubstreamDecoder;
use futures::StreamExt as _;
use tokio_util::sync::CancellationToken;

use super::bitstream::BFrameDetector;
use super::demux::{Sample, video_samples};
use super::observe::{RecordObservation, Stage};

/// The muxer's video timescale (falcon-media).
const VIDEO_TIMESCALE: f64 = 90_000.0;
/// Most rows read back from the throwaway index; a 30 s window holds ~15.
const PAGE: u32 = 10_000;

/// What the frame tap counted while the recorder consumed the stream.
#[derive(Debug, Default)]
struct Tap {
    frames: u64,
    keyframes: u64,
    b_frames: BFrameDetector,
}

/// Record `ingest` for `window` under `scratch` and verify what landed.
pub(crate) async fn record(
    ingest: Arc<dyn CameraIngest>,
    window: Duration,
    connect_timeout: Duration,
    scratch: &Path,
) -> Stage<RecordObservation> {
    match run(ingest, window, connect_timeout, scratch).await {
        Ok(observation) => Stage::Done(observation),
        Err((code, detail)) => Stage::failed(code, detail),
    }
}

type StageError = (&'static str, String);

async fn run(
    ingest: Arc<dyn CameraIngest>,
    window: Duration,
    connect_timeout: Duration,
    scratch: &Path,
) -> Result<RecordObservation, StageError> {
    let setup = |e: &dyn std::fmt::Display| ("record_setup_failed", e.to_string());

    let pool = Pool::connect(&DatabaseConfig {
        url: format!(
            "sqlite://{}?mode=rwc",
            scratch.join("index.sqlite").display()
        ),
        max_connections: 1,
        ..DatabaseConfig::default()
    })
    .await
    .map_err(|e| setup(&e))?;
    pool.migrate().await.map_err(|e| setup(&e))?;
    let repos = Repositories::from_pool(pool.clone());
    let storage =
        Arc::new(OpendalStorage::filesystem(scratch.join("objects")).map_err(|e| setup(&e))?);
    let media = Arc::new(ChunkStore::new(storage, Spool::dir(scratch.join("spool"))));

    let camera_id = CameraId::new();
    let now = jiff::Timestamp::now();
    repos
        .cameras
        .create(&Camera {
            id: camera_id,
            name: "doctor".to_string(),
            url: "doctor://".to_string(),
            transport: "tcp".to_string(),
            state: CameraState::Healthy,
            state_detail: None,
            created_at: now,
            updated_at: now,
        })
        .await
        .map_err(|e| setup(&e))?;

    let recorder = Recorder::new(
        RecorderConfig::defaults_for_camera(camera_id),
        media.clone(),
        Arc::new(Mp4SegmentMuxer::new()),
        Arc::new(AlwaysRecord),
        repos.segments.clone(),
        repos.chunks.clone(),
        repos.recordings.clone(),
        Arc::new(BroadcastEventBus::new(16)),
    );

    let (params, frames) = tokio::time::timeout(connect_timeout, ingest.start())
        .await
        .map_err(|_| {
            (
                "rtsp_main_failed",
                "timed out opening the stream".to_string(),
            )
        })?
        .map_err(|e| ("rtsp_main_failed", e.to_string()))?;
    let tap = Arc::new(Mutex::new(Tap::default()));
    let frames = tapped(frames, tap.clone());

    let cancel = CancellationToken::new();
    let timer = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(window).await;
            cancel.cancel();
        })
    };
    let outcome = recorder.run(params.clone(), frames, cancel).await;
    timer.abort();
    outcome.map_err(|e| ("record_failed", e.to_string()))?;

    let tap = std::mem::take(&mut *tap.lock().unwrap_or_else(PoisonError::into_inner));
    let mut observation = RecordObservation {
        requested_seconds: window.as_secs(),
        frames: tap.frames,
        keyframes: tap.keyframes,
        b_frames: tap.b_frames.evidence(),
        recordings: 0,
        fragments: 0,
        chunks: 0,
        init_ok: true,
        fragments_verified: 0,
        samples: 0,
        unaligned_fragments: 0,
        media_seconds: 0.0,
        decoded_pictures: None,
        errors: Vec::new(),
    };
    verify(&repos, &media, camera_id, &params, &mut observation)
        .await
        .map_err(|e| ("record_index_unreadable", e))?;
    Ok(observation)
}

/// Count frames and gather B-frame evidence as the recorder pulls them.
fn tapped(frames: FrameStream, tap: Arc<Mutex<Tap>>) -> FrameStream {
    Box::pin(frames.inspect(move |item| {
        if let Ok(frame) = item
            && matches!(frame.kind, falcon_media::FrameKind::Video(_))
        {
            let mut tap = tap.lock().unwrap_or_else(PoisonError::into_inner);
            tap.frames += 1;
            if frame.is_keyframe {
                tap.keyframes += 1;
            }
            tap.b_frames.observe(frame);
        }
    }))
}

/// Read back every indexed fragment and the init segment it plays with.
async fn verify(
    repos: &Repositories,
    media: &ChunkStore,
    camera_id: CameraId,
    params: &StreamParameters,
    obs: &mut RecordObservation,
) -> Result<(), String> {
    let recordings = repos
        .recordings
        .list_for_camera(camera_id, PAGE, 0)
        .await
        .map_err(|e| e.to_string())?;
    obs.recordings = u32::try_from(recordings.len()).unwrap_or(u32::MAX);
    let mut chunks = std::collections::BTreeSet::new();
    let mut first_fragment: Option<Vec<Bytes>> = None;

    for recording in recordings.iter().rev() {
        let init = match &recording.init_storage_key {
            Some(key) => match StorageKey::new(key.clone()) {
                Ok(key) => media.get_object(&key, camera_id).await.ok(),
                Err(_) => None,
            },
            None => None,
        };
        let segments = repos
            .segments
            .list_for_recording(recording.id, PAGE, 0)
            .await
            .map_err(|e| e.to_string())?;
        // A recording without footage has no init segment (adr/0090), and
        // the missing footage is a code of its own.
        obs.init_ok &= segments.is_empty() || init.as_deref().and_then(init_video_codec).is_some();
        for (index, segment) in segments.into_iter().enumerate() {
            obs.fragments += 1;
            chunks.insert(segment.storage_key.clone());
            let range = FragmentRange {
                offset: segment.byte_offset,
                len: segment.size_bytes,
            };
            let read = match StorageKey::new(segment.storage_key.clone()) {
                Ok(key) => media
                    .read_fragment(&key, camera_id, range)
                    .await
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            // A fragment is read as a player reads it: with its
            // recording's init segment, or not at all.
            let samples = read.and_then(|fragment| match &init {
                Some(init) => video_samples(init, &fragment)
                    .map(|samples| (fragment, samples))
                    .map_err(|e| e.to_string()),
                None => Err("no readable init segment".to_string()),
            });
            match samples {
                Ok((fragment, samples)) => {
                    obs.fragments_verified += 1;
                    obs.samples += samples.len() as u64;
                    obs.media_seconds += samples.iter().map(|s| f64::from(s.duration)).sum::<f64>()
                        / VIDEO_TIMESCALE;
                    if index > 0 && !samples.first().is_some_and(|s| s.sync) {
                        obs.unaligned_fragments += 1;
                    }
                    if first_fragment.is_none() && samples.first().is_some_and(|s| s.sync) {
                        first_fragment = Some(sample_bytes(&fragment, &samples));
                    }
                }
                Err(err) => obs
                    .errors
                    .push(format!("fragment {}: {err}", segment.sequence)),
            }
        }
    }
    obs.chunks = u32::try_from(chunks.len()).unwrap_or(u32::MAX);

    if params.video_codec == Some(VideoCodec::H264)
        && let Some(samples) = first_fragment
    {
        let params = params.clone();
        obs.decoded_pictures = tokio::task::spawn_blocking(move || decode_h264(&params, &samples))
            .await
            .ok();
    }
    Ok(())
}

fn sample_bytes(fragment: &Bytes, samples: &[Sample]) -> Vec<Bytes> {
    samples
        .iter()
        .map(|s| fragment.slice(s.range.clone()))
        .collect()
}

/// Decode the samples of one recorded H.264 fragment, returning how many
/// pictures came out. The stream's parameter sets lead the first sample,
/// as a player reading the init segment would supply them.
fn decode_h264(params: &StreamParameters, samples: &[Bytes]) -> u32 {
    let Ok(mut decoder) = SubstreamDecoder::new() else {
        return 0;
    };
    let mut pictures = 0u32;
    for (i, sample) in samples.iter().enumerate() {
        let Ok(annex_b) = falcon_media::nal::avc_to_annex_b(sample) else {
            continue;
        };
        let unit = if i == 0 {
            with_parameter_sets(params, &annex_b)
        } else {
            annex_b
        };
        if let Ok(Some(_)) = decoder.decode(&unit, Duration::ZERO, true) {
            pictures += 1;
        }
    }
    pictures
}
