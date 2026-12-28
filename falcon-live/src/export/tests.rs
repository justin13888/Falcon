//! The exporter over real storage and a real fragment index: what a scan
//! selects, what a read returns, and how the job queue runs.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use falcon_core::{CameraId, ClipExporter as _, ClipRange, ExportError, ExportState};
use falcon_db::{
    Chunk, ChunkRepo, ChunkState, HoldRepo, Pool, RecordingRepo, Segment, SegmentRepo,
    SqlxCameraRepo, SqlxChunkRepo, SqlxHoldRepo, SqlxRecordingRepo, SqlxSegmentRepo,
};
use falcon_storage::{
    ContentType, EncryptionError, Envelope, KeyVault, MemoryDekStore, OpendalStorage, SecretKey,
    Spool, Storage, StorageKey,
};
use jiff::{SignedDuration, Timestamp};

use super::remux::tests::{
    Footage, Recording, assert_holds, assert_shows_every_keyframe, recorded, speed, video_only,
};
use super::*;
use crate::test_helpers::{insert_camera, media};
use falcon_core::ClipBody;

/// Footage stored as the recorder stores it: fragments appended to chunks
/// of `per_chunk`, indexed, sealed. Fragment `i` starts `2 s × i` after
/// [`t0`] and is indexed as lasting 2 s.
struct Rig {
    exporter: Exporter,
    chunks: Arc<dyn ChunkRepo>,
    holds: Arc<dyn HoldRepo>,
    media: Arc<ChunkStore>,
    camera: CameraId,
    footage: Footage,
    /// Each fragment's chunk key.
    keys: Vec<String>,
}

fn t0() -> Timestamp {
    Timestamp::from_second(1_800_000_000).unwrap()
}

fn at(seconds: i64) -> Timestamp {
    t0() + SignedDuration::from_secs(seconds)
}

/// How the rig stores its footage.
#[derive(Debug, Clone, Copy, Default)]
struct Stored {
    /// Seal fragments and init segments, as an encrypted deployment does.
    encrypted: bool,
    /// Leave each recording's last chunk open, its fragments still in the
    /// spool, as a recording in progress does.
    last_open: bool,
}

struct StaticVault;

#[async_trait::async_trait]
impl KeyVault for StaticVault {
    async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
        SecretKey::from_slice(&[7u8; 32])
    }
}

async fn rig(recordings: &[Recording], per_chunk: usize) -> Rig {
    rig_stored(recordings, per_chunk, Stored::default()).await
}

async fn rig_stored(recordings: &[Recording], per_chunk: usize, stored: Stored) -> Rig {
    let footage = recorded(recordings).await;
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let camera = CameraId::new();
    insert_camera(&SqlxCameraRepo::new(pool.clone()), camera).await;
    let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
    let media = if stored.encrypted {
        Arc::new(
            ChunkStore::new(storage, Spool::memory()).with_encryption(Arc::new(Envelope::new(
                Arc::new(StaticVault),
                Arc::new(MemoryDekStore::default()),
            ))),
        )
    } else {
        media(storage)
    };
    let recordings_repo: Arc<dyn RecordingRepo> = Arc::new(SqlxRecordingRepo::new(pool.clone()));
    let segments: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
    let chunks: Arc<dyn ChunkRepo> = Arc::new(SqlxChunkRepo::new(pool.clone()));

    let mut keys = Vec::new();
    let mut i = 0usize;
    for (r, init) in footage.inits.iter().enumerate() {
        let frags: Vec<&Bytes> = footage
            .fragments
            .iter()
            .filter(|(fr, _)| *fr == r)
            .map(|(_, b)| b)
            .collect();
        let rec = recordings_repo
            .start(camera, at(2 * i as i64))
            .await
            .unwrap();
        let init_key = format!("cameras/{camera}/recording-{}/init.m4s", rec.id);
        media
            .put_object(
                &StorageKey::new(init_key.clone()).unwrap(),
                camera,
                init.clone(),
                ContentType::video_mp4(),
            )
            .await
            .unwrap();
        recordings_repo
            .set_init_key(rec.id, &init_key)
            .await
            .unwrap();
        let groups = frags.chunks(per_chunk).count();
        for (c, group) in frags.chunks(per_chunk).enumerate() {
            let key = format!("cameras/{camera}/recording-{}/chunk-{c}.m4s", rec.id);
            let skey = StorageKey::new(key.clone()).unwrap();
            chunks
                .open(&Chunk {
                    storage_key: key.clone(),
                    recording_id: rec.id,
                    camera_id: camera,
                    started_at: at(2 * i as i64),
                    ended_at: at(2 * i as i64),
                    size_bytes: 0,
                    state: ChunkState::Open,
                    motion: false,
                    tier: falcon_db::ChunkTier::Pending,
                })
                .await
                .unwrap();
            media.begin(&skey).await.unwrap();
            for bytes in group {
                let range = media.append(&skey, camera, (*bytes).clone()).await.unwrap();
                segments
                    .insert(&Segment {
                        id: falcon_core::SegmentId::new(),
                        recording_id: rec.id,
                        camera_id: camera,
                        sequence: keys.len() as u64,
                        started_at: at(2 * i as i64),
                        duration_seconds: 2.0,
                        size_bytes: range.len,
                        storage_key: key.clone(),
                        byte_offset: range.offset,
                        content_type: "video/mp4".into(),
                        is_keyframe_aligned: true,
                    })
                    .await
                    .unwrap();
                keys.push(key.clone());
                i += 1;
            }
            if stored.last_open && c + 1 == groups {
                continue;
            }
            let size = media.seal(&skey).await.unwrap();
            chunks
                .seal(&key, at(2 * i as i64), size, true)
                .await
                .unwrap();
        }
    }
    Rig {
        exporter: Exporter::new(
            Arc::clone(&media),
            chunks.clone(),
            segments,
            recordings_repo,
        ),
        chunks,
        holds: Arc::new(SqlxHoldRepo::new(pool)),
        media,
        camera,
        footage,
        keys,
    }
}

impl Rig {
    fn queue(&self, limits: QueueLimits) -> Arc<ExportQueue> {
        ExportQueue::new(self.exporter.clone(), self.holds.clone(), limits)
    }

    /// Whether a retention hold pins each fragment's chunk.
    async fn held(&self) -> Vec<bool> {
        let mut held = Vec::new();
        for key in &self.keys {
            held.push(self.chunks.is_held(key).await.unwrap());
        }
        held
    }

    fn range(&self, from: i64, to: i64) -> ClipRange {
        ClipRange {
            camera_id: self.camera,
            from: at(from),
            to: at(to),
        }
    }

    async fn scan(&self, from: i64, to: i64) -> Option<Clip> {
        self.exporter
            .scan(
                self.range(from, to),
                None,
                &|_, _| {},
                &AtomicBool::new(false),
            )
            .await
            .unwrap()
    }
}

/// The whole clip, read in spans of `span` bytes, taking short reads.
async fn read_all(clip: &Clip, span: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while (out.len() as u64) < clip.len() {
        let first = out.len() as u64;
        let last = (first + span - 1).min(clip.len() - 1);
        let bytes = clip.read(first, last).await.unwrap();
        assert!(!bytes.is_empty(), "a read returns at least one byte");
        assert!(
            bytes.len() as u64 <= last - first + 1,
            "never more than asked"
        );
        out.extend_from_slice(&bytes);
    }
    out
}

fn two_recordings() -> Vec<Recording> {
    vec![
        video_only(&[&[40, 9, 8], &[41, 7], &[42, 6, 6]]),
        video_only(&[&[43, 5], &[44]]),
    ]
}

#[tokio::test]
async fn a_scan_reads_back_as_the_recorded_samples_in_any_spans() {
    let rig = rig(&two_recordings(), 2).await;
    let clip = rig.scan(0, 60).await.expect("footage in range");
    let whole = read_all(&clip, u64::MAX / 2).await;
    assert_eq!(whole.len() as u64, clip.len());
    for span in [1, 7, 64, 1000] {
        assert_eq!(read_all(&clip, span).await, whole, "span {span}");
    }
    assert_holds(&whole, &rig.footage, &[0, 1, 2, 3, 4]);
}

/// Export encrypted footage stored as `stored`, inline and through a job,
/// and check both read back as the recorded samples.
async fn exports_encrypted(stored: Stored) -> Rig {
    let rig = rig_stored(&two_recordings(), 2, stored).await;
    // What is stored is sealed: no fragment's plaintext is in it.
    for (key, (_, plain)) in rig.keys.iter().zip(&rig.footage.fragments) {
        let key = StorageKey::new(key.clone()).unwrap();
        let raw = match rig.media.storage().get(&key).await {
            Ok(raw) => raw,
            Err(StorageError::NotFound { .. }) => continue,
            Err(e) => panic!("{e}"),
        };
        assert!(!raw.windows(plain.len()).any(|w| w == &plain[..]));
    }
    let clip = rig.scan(0, 60).await.expect("footage in range");
    assert_holds(&read_all(&clip, 1000).await, &rig.footage, &[0, 1, 2, 3, 4]);

    let queue = rig.queue(QueueLimits::default());
    let job = queue
        .submit("user:a".into(), rig.range(0, 60), None)
        .await
        .unwrap();
    queue.run_next().await;
    let body = queue.download(job.id).expect("ready");
    let mut file = Vec::new();
    while (file.len() as u64) < body.len() {
        let first = file.len() as u64;
        file.extend_from_slice(&body.read(first, body.len() - 1).await.unwrap());
    }
    assert_holds(&file, &rig.footage, &[0, 1, 2, 3, 4]);
    rig
}

#[tokio::test]
async fn encrypted_footage_already_uploaded_exports_and_downloads() {
    let rig = exports_encrypted(Stored {
        encrypted: true,
        last_open: false,
    })
    .await;
    assert!(rig.media.spooled().await.unwrap().is_empty());
}

#[tokio::test]
async fn encrypted_footage_still_in_the_spool_exports_and_downloads() {
    let rig = exports_encrypted(Stored {
        encrypted: true,
        last_open: true,
    })
    .await;
    // Each recording's last chunk is open: fragment 2's, and 3 and 4's.
    let spooled: Vec<String> = rig
        .media
        .spooled()
        .await
        .unwrap()
        .iter()
        .map(|k| k.as_str().to_owned())
        .collect();
    assert_eq!(spooled.len(), 2);
    assert!(spooled.contains(&rig.keys[2]) && spooled.contains(&rig.keys[4]));
}

/// Issue #46: a server that does not record the camera cannot read the chunk
/// still in the recorder's spool. It says so rather than leave the newest
/// footage out, and exports it all once the chunk is sealed.
#[tokio::test]
async fn footage_in_another_servers_spool_is_never_left_out_unsaid() {
    let stored = Stored {
        last_open: true,
        ..Stored::default()
    };
    let recorder = rig_stored(&[video_only(&[&[40, 9], &[41, 7], &[42]])], 2, stored).await;
    let elsewhere = Exporter {
        media: media(recorder.media.storage().clone()),
        ..recorder.exporter.clone()
    };
    let queue = ExportQueue::new(elsewhere, recorder.holds.clone(), QueueLimits::default());
    let whole = recorder.range(0, 60);
    let export = async || {
        let job = queue.submit("user:a".into(), whole, None).await.unwrap();
        queue.run_next().await;
        queue.job(job.id).unwrap().state
    };

    let refused = queue.clip(whole).await.err().unwrap().to_string();
    assert!(refused.contains("still being recorded"), "{refused}");
    let ExportState::Failed { reason } = export().await else {
        panic!("an export without its newest footage");
    };
    assert!(reason.contains("still being recorded"), "{reason}");
    // What is sealed is anybody's to read.
    assert!(queue.clip(recorder.range(0, 4)).await.is_ok());

    let open = &recorder.keys[2];
    let key = StorageKey::new(open.clone()).unwrap();
    let size = recorder.media.seal(&key).await.unwrap();
    recorder.chunks.seal(open, at(6), size, true).await.unwrap();
    let theirs = recorder.scan(0, 60).await.unwrap();
    let ours = queue.clip(whole).await.unwrap();
    assert_eq!(ours.etag(), ClipBody::etag(&theirs), "the same clip");
    assert!(matches!(export().await, ExportState::Ready { .. }));
}

#[tokio::test]
async fn only_fragments_overlapping_the_range_are_exported() {
    // Fragments start at 0, 2, 4, 6 and 8 s and last 2 s.
    let rig = rig(&two_recordings(), 2).await;
    let clip = rig.scan(3, 6).await.unwrap();
    // [2, 4) overlaps 3; [4, 6) is inside; [6, 8) starts at the end.
    assert_holds(&read_all(&clip, 4096).await, &rig.footage, &[1, 2]);
    let clip = rig.scan(4, 5).await.unwrap();
    assert_holds(&read_all(&clip, 4096).await, &rig.footage, &[2]);
}

#[tokio::test]
async fn a_repeated_inline_clip_reuses_its_scan() {
    let rig = rig(&two_recordings(), 2).await;
    let queue = rig.queue(QueueLimits::default());
    let first = queue.clip(rig.range(0, 60)).await.unwrap();
    // With every init segment gone, a new scan would find no footage; a
    // player's next Range request still gets the clip it started on.
    delete_inits(&rig).await;
    let again = queue.clip(rig.range(0, 60)).await.unwrap();
    assert_eq!(again.etag(), first.etag());
    assert_eq!(again.len(), first.len());
    // Another range is scanned anew.
    assert!(matches!(
        queue.clip(rig.range(0, 5)).await,
        Err(ExportError::NoFootage)
    ));
}

/// Delete every recording's init segment, so a new scan finds no footage
/// and only a reused layout still serves.
async fn delete_inits(rig: &Rig) {
    for key in &rig.keys {
        let recording = key.rsplit_once('/').unwrap().0;
        let _ = rig
            .media
            .delete(&StorageKey::new(format!("{recording}/init.m4s")).unwrap())
            .await;
    }
}

#[tokio::test]
async fn inline_scans_past_the_limit_are_refused_but_reuse_is_not() {
    let rig = rig(&two_recordings(), 2).await;
    let one = rig.queue(QueueLimits {
        inline: 1,
        ..QueueLimits::default()
    });
    // A finished scan gives its permit back.
    one.clip(rig.range(0, 60)).await.unwrap();
    one.clip(rig.range(0, 5)).await.unwrap();

    let none = rig.queue(QueueLimits {
        inline: 0,
        ..QueueLimits::default()
    });
    assert!(matches!(
        none.clip(rig.range(0, 60)).await,
        Err(ExportError::Busy)
    ));
    // A permit is taken only to scan: one held still lets reuse through.
    let _held = one.inline.try_acquire().unwrap();
    assert!(matches!(
        one.clip(rig.range(0, 30)).await,
        Err(ExportError::Busy)
    ));
    assert!(one.clip(rig.range(0, 60)).await.is_ok());
}

#[tokio::test]
async fn reused_inline_layouts_are_bounded_and_expire() {
    let rig = rig(&two_recordings(), 2).await;
    let bounded = rig.queue(QueueLimits {
        recent: 1,
        ..QueueLimits::default()
    });
    let expiring = rig.queue(QueueLimits {
        recent_ttl: SignedDuration::ZERO,
        ..QueueLimits::default()
    });
    bounded.clip(rig.range(0, 60)).await.unwrap();
    bounded.clip(rig.range(0, 5)).await.unwrap();
    expiring.clip(rig.range(0, 60)).await.unwrap();
    delete_inits(&rig).await;
    assert!(bounded.clip(rig.range(0, 5)).await.is_ok(), "the latest");
    assert!(
        matches!(
            bounded.clip(rig.range(0, 60)).await,
            Err(ExportError::NoFootage)
        ),
        "the oldest past the bound is scanned anew"
    );
    assert!(matches!(
        expiring.clip(rig.range(0, 60)).await,
        Err(ExportError::NoFootage)
    ));
}

#[tokio::test]
async fn a_range_with_no_footage_has_no_clip() {
    let rig = rig(&two_recordings(), 2).await;
    assert!(rig.scan(-100, -50).await.is_none());
    assert!(rig.scan(100, 200).await.is_none());
    let queue = rig.queue(QueueLimits::default());
    assert!(matches!(
        queue.clip(rig.range(100, 200)).await,
        Err(ExportError::NoFootage)
    ));
}

#[tokio::test]
async fn a_recording_without_an_init_segment_is_skipped() {
    let rig = rig(&two_recordings(), 2).await;
    // The second recording's init object is gone.
    let second = rig.keys[3].rsplit_once('/').unwrap().0;
    rig.media
        .delete(&StorageKey::new(format!("{second}/init.m4s")).unwrap())
        .await
        .unwrap();
    let clip = rig.scan(0, 60).await.unwrap();
    assert_holds(&read_all(&clip, 4096).await, &rig.footage, &[0, 1, 2]);
}

#[tokio::test]
async fn the_etag_names_the_footage_and_the_filename_the_range() {
    let rig = rig(&two_recordings(), 2).await;
    let a = rig.scan(0, 60).await.unwrap();
    let b = rig.scan(0, 60).await.unwrap();
    let c = rig.scan(0, 5).await.unwrap();
    assert_eq!(ClipBody::etag(&a), ClipBody::etag(&b));
    assert_ne!(ClipBody::etag(&a), ClipBody::etag(&c));
    assert_eq!(
        ClipBody::filename(&c),
        format!(
            "falcon-{}-20270115T080000Z-20270115T080005Z.mp4",
            rig.camera
        )
    );
}

#[tokio::test]
async fn footage_deleted_after_the_scan_fails_the_read_not_the_header() {
    let rig = rig(&two_recordings(), 2).await;
    let clip = rig.scan(0, 60).await.unwrap();
    let header = clip.file.layout.header.len() as u64;
    for key in &rig.keys {
        rig.media
            .delete(&StorageKey::new(key.clone()).unwrap())
            .await
            .unwrap();
    }
    assert_eq!(clip.read(0, header - 1).await.unwrap().len() as u64, header);
    assert!(matches!(
        clip.read(header, header).await,
        Err(LiveError::ClipChanged)
    ));
    assert!(matches!(
        clip.read(clip.len(), clip.len()).await,
        Err(LiveError::ClipChanged)
    ));
}

#[tokio::test]
async fn a_job_runs_to_ready_and_downloads_its_clip() {
    let rig = rig(&two_recordings(), 2).await;
    let queue = rig.queue(QueueLimits::default());
    let job = queue
        .submit("user:a".into(), rig.range(0, 60), None)
        .await
        .unwrap();
    assert_eq!(job.state, ExportState::Queued);
    assert!(queue.download(job.id).is_none(), "nothing to download yet");
    queue.run_next().await;
    let done = queue.job(job.id).unwrap();
    let ExportState::Ready { size_bytes } = done.state else {
        panic!("{:?}", done.state);
    };
    assert!(done.finished_at.is_some() && done.expires_at > done.finished_at);
    let body = queue.download(job.id).unwrap();
    assert_eq!(body.len(), size_bytes);
    let mut file = Vec::new();
    while (file.len() as u64) < body.len() {
        let first = file.len() as u64;
        file.extend_from_slice(&body.read(first, body.len() - 1).await.unwrap());
    }
    assert_holds(&file, &rig.footage, &[0, 1, 2, 3, 4]);
    assert_eq!(queue.jobs(), vec![done]);
}

/// adr/0071. The footage's payloads are no decodable video, so a decoder or
/// encoder anywhere on the way would fail the job rather than return them.
#[tokio::test]
async fn a_timelapse_job_downloads_the_recorded_keyframes_alone() {
    let rig = rig(&two_recordings(), 2).await;
    let queue = rig.queue(QueueLimits::default());
    let job = queue
        .submit("user:a".into(), rig.range(0, 60), Some(speed(2)))
        .await
        .unwrap();
    assert_eq!(job.timelapse, Some(speed(2)));
    queue.run_next().await;
    let body = queue.download(job.id).expect("ready");
    let mut file = Vec::new();
    while (file.len() as u64) < body.len() {
        let first = file.len() as u64;
        file.extend_from_slice(&body.read(first, body.len() - 1).await.unwrap());
    }
    assert_shows_every_keyframe(&file, &rig.footage);
    assert!(
        body.filename().ends_with("Z-timelapse.mp4"),
        "{}",
        body.filename()
    );

    let clip = queue.clip(rig.range(0, 60)).await.unwrap();
    assert_ne!(clip.etag(), body.etag());
    assert!(clip.len() > body.len());
}

#[tokio::test]
async fn a_retained_clip_holds_no_fragment_a_download_read() {
    let rig = rig(&two_recordings(), 2).await;
    let queue = rig.queue(QueueLimits::default());
    let job = queue
        .submit("user:a".into(), rig.range(0, 60), None)
        .await
        .unwrap();
    queue.run_next().await;
    // The job's layout is the scan's: the payload starts after its header.
    let payload = rig.scan(0, 60).await.unwrap().file.layout.header.len() as u64;
    // Reading the first payload byte caches its fragment for that
    // download only.
    let first = queue.download(job.id).unwrap();
    let byte = first.read(payload, payload).await.unwrap();
    for key in &rig.keys {
        rig.media
            .delete(&StorageKey::new(key.clone()).unwrap())
            .await
            .unwrap();
    }
    assert_eq!(first.read(payload, payload).await.unwrap(), byte);
    // A later download starts with nothing cached, so it reads storage.
    let second = queue.download(job.id).unwrap();
    assert!(second.read(payload, payload).await.is_err());
    // Once a download ends, nothing it read is kept.
    drop(first);
    let third = queue.download(job.id).unwrap();
    assert!(third.read(payload, payload).await.is_err());
}

#[tokio::test]
async fn a_job_over_a_range_with_no_footage_fails() {
    let rig = rig(&two_recordings(), 2).await;
    let queue = rig.queue(QueueLimits::default());
    let job = queue
        .submit("user:a".into(), rig.range(100, 200), None)
        .await
        .unwrap();
    queue.run_next().await;
    assert_eq!(
        queue.job(job.id).unwrap().state,
        ExportState::Failed {
            reason: "no footage in the range".into()
        }
    );
    assert!(queue.download(job.id).is_none());
}

#[tokio::test]
async fn the_queue_refuses_a_job_past_its_waiting_limit() {
    let rig = rig(&two_recordings(), 2).await;
    let limits = QueueLimits {
        waiting: 2,
        ..QueueLimits::default()
    };
    let queue = rig.queue(limits);
    let first = queue
        .submit("user:a".into(), rig.range(0, 60), None)
        .await
        .unwrap();
    queue
        .submit("user:a".into(), rig.range(0, 60), None)
        .await
        .unwrap();
    assert!(matches!(
        queue.submit("user:a".into(), rig.range(0, 60), None).await,
        Err(ExportError::QueueFull)
    ));
    // Removing a waiting job cancels it and frees its place.
    assert_eq!(queue.remove(first.id).await.unwrap().id, first.id);
    assert!(queue.job(first.id).is_none());
    queue
        .submit("user:a".into(), rig.range(0, 60), None)
        .await
        .unwrap();
    // A running job no longer waits.
    queue.run_next().await;
    queue
        .submit("user:a".into(), rig.range(0, 60), None)
        .await
        .unwrap();
    assert_eq!(queue.jobs().len(), 3);
}

#[tokio::test]
async fn finished_jobs_expire_and_are_bounded() {
    let rig = rig(&two_recordings(), 2).await;
    let expiring = rig.queue(QueueLimits {
        ttl: SignedDuration::ZERO,
        ..QueueLimits::default()
    });
    let job = expiring
        .submit("user:a".into(), rig.range(0, 60), None)
        .await
        .unwrap();
    expiring.run_next().await;
    assert!(expiring.job(job.id).is_none(), "expired as it finished");

    let bounded = rig.queue(QueueLimits {
        retained: 1,
        ..QueueLimits::default()
    });
    let old = bounded
        .submit("user:a".into(), rig.range(0, 60), None)
        .await
        .unwrap();
    bounded.run_next().await;
    let new = bounded
        .submit("user:a".into(), rig.range(0, 5), None)
        .await
        .unwrap();
    bounded.run_next().await;
    assert!(
        bounded.job(old.id).is_none(),
        "the oldest finished is forgotten"
    );
    assert!(bounded.download(new.id).is_some());
}

/// Issue #135: a finished job that is removed leaves its place to an older
/// one, even when the place was needed just before.
#[tokio::test]
async fn removing_a_finished_job_keeps_an_older_one() {
    let rig = rig(&two_recordings(), 2).await;
    let queue = rig.queue(QueueLimits {
        retained: 1,
        ..QueueLimits::default()
    });
    let mut jobs = Vec::new();
    for _ in 0..2 {
        let job = queue.submit("user:a".into(), rig.range(0, 60), None);
        jobs.push(job.await.unwrap().id);
        queue.run_next().await;
    }
    assert_eq!(queue.remove(jobs[1]).await.unwrap().id, jobs[1]);
    assert!(queue.download(jobs[0]).is_some());
}

#[tokio::test]
async fn a_cancelled_scan_stops_without_a_clip() {
    let rig = rig(&two_recordings(), 2).await;
    let cancelled = AtomicBool::new(true);
    let clip = rig
        .exporter
        .scan(rig.range(0, 60), None, &|_, _| {}, &cancelled)
        .await
        .unwrap();
    assert!(clip.is_none());
}

/// adr/0066: a job's footage cannot be deleted from its submission until it
/// finishes, whether or not it found any, and nothing outside its range is
/// held.
#[tokio::test]
async fn a_job_holds_its_range_until_it_finishes() {
    // Chunks of one fragment: [0, 2], [2, 4], [4, 6], [6, 8], [8, 10].
    let rig = rig(&two_recordings(), 1).await;
    let queue = rig.queue(QueueLimits::default());
    let job = queue
        .submit("user:a".into(), rig.range(3, 5), None)
        .await
        .unwrap();
    assert_eq!(rig.held().await, [false, true, true, false, false]);
    queue.run_next().await;
    assert!(queue.job(job.id).unwrap().finished_at.is_some());
    assert_eq!(rig.held().await, [false; 5], "ready");

    delete_inits(&rig).await;
    let job = queue
        .submit("user:a".into(), rig.range(3, 5), None)
        .await
        .unwrap();
    assert_eq!(rig.held().await, [false, true, true, false, false]);
    queue.run_next().await;
    assert!(matches!(
        queue.job(job.id).unwrap().state,
        ExportState::Failed { .. }
    ));
    assert_eq!(rig.held().await, [false; 5], "failed");
}

/// A job whose hold cannot be written is refused, not run unheld.
#[tokio::test]
async fn a_job_whose_hold_cannot_be_written_is_refused() {
    let rig = rig(&two_recordings(), 1).await;
    let mut holds = falcon_db::MockHoldRepo::new();
    holds.expect_hold_export().returning(|_, _, _, _| {
        Err(falcon_db::DbError::Conflict {
            entity: "hold",
            key: "export".into(),
        })
    });
    holds.expect_release_export().returning(|_| Ok(()));
    let queue = ExportQueue::new(
        rig.exporter.clone(),
        Arc::new(holds),
        QueueLimits::default(),
    );
    assert!(matches!(
        queue.submit("user:a".into(), rig.range(3, 5), None).await,
        Err(ExportError::Failed(_))
    ));
    assert!(queue.jobs().is_empty());
}

/// Issue #135: a hold the database did not confirm refuses its job as one to
/// ask for again, and is let go of, as it may have been stored.
#[tokio::test]
async fn a_hold_that_was_not_confirmed_is_let_go_of() {
    let rig = rig(&two_recordings(), 1).await;
    let closed = Pool::connect_in_memory_for_tests().await.unwrap();
    closed.shutdown(false).await;
    let lost = SqlxHoldRepo::new(closed);
    let export = falcon_core::ExportId::new();
    let error = lost.release_export(export).await.unwrap_err();
    let error = parking_lot::Mutex::new(Some(error));
    let held = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let mut holds = falcon_db::MockHoldRepo::new();
    let taken = held.clone();
    holds.expect_hold_export().returning(move |id, _, _, _| {
        taken.lock().push(id);
        Err(error.lock().take().unwrap())
    });
    let released = held.clone();
    holds.expect_release_export().returning(move |id| {
        released.lock().retain(|held| *held != id);
        Ok(())
    });
    let queue = ExportQueue::new(
        rig.exporter.clone(),
        Arc::new(holds),
        QueueLimits::default(),
    );
    let refused = queue.submit("user:a".into(), rig.range(3, 5), None).await;
    let refused = refused.unwrap_err();
    assert!(matches!(refused, ExportError::OutOfReach(_)), "{refused:?}");
    assert!(queue.jobs().is_empty());
    assert!(held.lock().is_empty());
}

/// Issue #135: a hold that cannot be released, which then lapses, changes
/// neither why a job is refused nor that a deleted one is gone.
#[tokio::test]
async fn a_failed_release_changes_no_answer() {
    let rig = rig(&two_recordings(), 1).await;
    let conflict = || falcon_db::DbError::Conflict {
        entity: "hold",
        key: "export".into(),
    };
    let mut holds = falcon_db::MockHoldRepo::new();
    let mut taken = 0;
    holds.expect_hold_export().returning(move |_, _, _, _| {
        taken += 1;
        if taken == 1 { Ok(()) } else { Err(conflict()) }
    });
    holds
        .expect_release_export()
        .times(2)
        .returning(move |_| Err(conflict()));
    let queue = ExportQueue::new(
        rig.exporter.clone(),
        Arc::new(holds),
        QueueLimits::default(),
    );
    let submit = || queue.submit("user:a".into(), rig.range(3, 5), None);
    let job = submit().await.unwrap();
    assert!(matches!(submit().await, Err(ExportError::Failed(_))));
    assert_eq!(queue.remove(job.id).await, Some(job));
    assert!(queue.jobs().is_empty());
}

/// Removing an unfinished job releases its footage, and a refused one never
/// holds any.
#[tokio::test]
async fn a_removed_or_refused_job_holds_nothing() {
    let rig = rig(&two_recordings(), 1).await;
    let queue = rig.queue(QueueLimits {
        waiting: 1,
        ..QueueLimits::default()
    });
    let job = queue
        .submit("user:a".into(), rig.range(3, 5), None)
        .await
        .unwrap();
    assert!(matches!(
        queue.submit("user:a".into(), rig.range(7, 9), None).await,
        Err(ExportError::QueueFull)
    ));
    assert_eq!(rig.held().await, [false, true, true, false, false]);
    queue.remove(job.id).await.unwrap();
    assert_eq!(rig.held().await, [false; 5]);

    // Submissions racing for the last place: the loser lets go.
    let (a, b) = tokio::join!(
        queue.submit("user:a".into(), rig.range(3, 5), None),
        queue.submit("user:a".into(), rig.range(7, 9), None),
    );
    let kept = match (a, b) {
        (Ok(_), Err(ExportError::QueueFull)) => [false, true, true, false, false],
        (Err(ExportError::QueueFull), Ok(_)) => [false, false, false, true, true],
        other => panic!("one place for two jobs: {other:?}"),
    };
    assert_eq!(rig.held().await, kept);
}

/// The worker keeps an unfinished job's hold from lapsing, however long the
/// job waits; a finished one's is not taken again.
#[tokio::test]
async fn unfinished_jobs_renew_their_holds() {
    let rig = rig(&two_recordings(), 1).await;
    let queue = rig.queue(QueueLimits::default());
    let done = queue
        .submit("user:a".into(), rig.range(7, 9), None)
        .await
        .unwrap();
    queue.run_next().await;
    let waiting = queue
        .submit("user:a".into(), rig.range(3, 5), None)
        .await
        .unwrap();
    // As if no renewal had run for a whole lease.
    let past = Timestamp::now() - SignedDuration::from_secs(1);
    rig.holds
        .renew_exports(&[done.id, waiting.id], past)
        .await
        .unwrap();
    assert_eq!(rig.held().await, [false; 5]);
    queue.renew_holds().await;
    assert_eq!(rig.held().await, [false, true, true, false, false]);
}

/// The running worker is what renews them.
#[tokio::test]
async fn the_worker_renews_holds_until_shutdown() {
    let rig = rig(&two_recordings(), 1).await;
    let mut holds = falcon_db::MockHoldRepo::new();
    let (renewed, mut renewals) = tokio::sync::mpsc::unbounded_channel();
    holds.expect_renew_exports().returning(move |_, until| {
        renewed.send(until).unwrap();
        Ok(())
    });
    let queue = ExportQueue::new(
        rig.exporter.clone(),
        Arc::new(holds),
        QueueLimits::default(),
    );
    tokio::time::pause();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let worker = tokio::spawn(queue.run(async {
        let _ = stopped.await;
    }));
    for _ in 0..2 {
        let until = renewals.recv().await.unwrap();
        assert!(until > Timestamp::now() + SignedDuration::from_mins(9));
    }
    stop.send(()).unwrap();
    worker.await.unwrap();
}

/// A scan that panics fails its job when the worker is restarted, and lets
/// its footage go; the jobs behind it still run.
#[tokio::test]
async fn a_restarted_worker_fails_the_job_its_panic_left_running() {
    let rig = rig(&two_recordings(), 1).await;
    let mut segments = falcon_db::MockSegmentRepo::new();
    segments
        .expect_list_for_camera_in_window()
        .times(1)
        .returning(|_, _, _, _| panic!("the first scan panics"));
    segments
        .expect_list_for_camera_in_window()
        .returning(|_, _, _, _| Ok(Vec::new()));
    let mut holds = falcon_db::MockHoldRepo::new();
    holds.expect_hold_export().returning(|_, _, _, _| Ok(()));
    let (released, mut releases) = tokio::sync::mpsc::unbounded_channel();
    holds.expect_release_export().returning(move |id| {
        released.send(id).unwrap();
        Ok(())
    });
    let queue = ExportQueue::new(
        Exporter {
            segments: Arc::new(segments),
            ..rig.exporter.clone()
        },
        Arc::new(holds),
        QueueLimits::default(),
    );
    let broken = queue
        .submit("user:a".into(), rig.range(3, 5), None)
        .await
        .unwrap();
    let next = queue
        .submit("user:a".into(), rig.range(7, 9), None)
        .await
        .unwrap();

    let crashed = tokio::spawn(queue.clone().run(std::future::pending::<()>())).await;
    assert!(crashed.unwrap_err().is_panic());
    assert!(matches!(
        queue.job(broken.id).unwrap().state,
        ExportState::Running { .. }
    ));

    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let worker = tokio::spawn(queue.clone().run(async {
        let _ = stopped.await;
    }));
    assert_eq!(releases.recv().await, Some(broken.id));
    assert_eq!(releases.recv().await, Some(next.id));
    stop.send(()).unwrap();
    worker.await.unwrap();
    let failed = queue.job(broken.id).unwrap();
    assert_eq!(
        failed.state,
        ExportState::Failed {
            reason: "the export was interrupted".into()
        }
    );
    assert!(failed.finished_at.is_some() && failed.expires_at > failed.finished_at);
}

#[tokio::test]
async fn an_export_of_an_unknown_camera_has_no_footage() {
    let rig = rig(&two_recordings(), 2).await;
    let queue = rig.queue(QueueLimits::default());
    let range = ClipRange {
        camera_id: CameraId::new(),
        ..rig.range(0, 60)
    };
    assert!(matches!(
        queue.submit("user:a".into(), range, None).await,
        Err(ExportError::NoFootage)
    ));
}

struct Signer(manifest::ManifestKey);

#[async_trait::async_trait]
impl manifest::Attestor for Signer {
    async fn attest(
        &self,
        statement: manifest::Statement,
    ) -> Result<falcon_core::SignedManifest, falcon_core::PortError> {
        let manifest = manifest::Manifest::new(statement, "Porch".into(), Vec::new(), "1".into());
        self.0.sign(&manifest).map_err(falcon_core::PortError::new)
    }

    async fn public_key(&self) -> Result<String, falcon_core::PortError> {
        Ok(self.0.public())
    }
}

#[tokio::test]
async fn a_jobs_manifest_is_of_the_file_it_downloads() {
    let mut rig = rig(&two_recordings(), 2).await;
    let key = manifest::ManifestKey::generate().unwrap();
    let key = manifest::ManifestKey::from_pkcs8(&key).unwrap();
    rig.exporter = rig.exporter.clone().attested_by(Arc::new(Signer(key)));
    let queue = ExportQueue::new(
        rig.exporter.clone(),
        rig.holds.clone(),
        QueueLimits::default(),
    );
    // A minute more than there is footage for.
    let range = rig.range(0, 120);
    let job = queue.submit("user:a".into(), range, None).await.unwrap();
    assert!(queue.manifest(job.id).is_none());
    queue.run_next().await;

    let file = queue.download(job.id).unwrap();
    let bytes = file.read(0, file.len() - 1).await.unwrap();
    let mut whole = bytes.to_vec();
    while (whole.len() as u64) < file.len() {
        let at = whole.len() as u64;
        whole.extend_from_slice(&file.read(at, file.len() - 1).await.unwrap());
    }
    let signed = queue.manifest(job.id).unwrap();
    let key = queue.signing_key().await.unwrap();
    let manifest = manifest::verify(&whole[..], &signed, &key).unwrap();
    assert_eq!(manifest.file.name, file.filename());
    assert_eq!(manifest.footage.len(), 1);
    assert_eq!(manifest.footage[0].from, t0());
    let end = manifest.footage[0].to;
    let missing = manifest::Span {
        from: end,
        to: at(120),
    };
    assert_eq!(manifest.gaps, [missing]);
}
