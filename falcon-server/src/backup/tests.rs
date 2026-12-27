#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use falcon_core::{
    BroadcastEventBus, CameraId, CameraState, Clock, EventBus, FalconConfig, GracefulShutdown,
    HealthSignal, KeyVaultConfig, SegmentId, SnapshotConfig, StillId, StillKind, StillRow,
    StillStore as _, StorageBackendConfig, WallClock,
};
use falcon_db::{Camera, Chunk, ChunkState, ChunkTier, Pool, ReplicationOp, Repositories, Segment};
use falcon_storage::{
    ChunkStore, ContentType, EncryptionError, Envelope, FragmentRange, MemoryDekStore,
    OpendalStorage, Storage, StorageKey, build_key_vault,
};
use futures::StreamExt as _;
use jiff::{SignedDuration, Timestamp};

use super::archive::Archive;
use super::schedule::{Snapshotter, report};
use super::*;
use crate::stills::MediaStills;

const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xD9];

fn at(second: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000 + second).unwrap()
}

fn vault(dir: &Path, key: u8) -> KeyVaultConfig {
    let path = dir.join(format!("master-{key}.key"));
    std::fs::write(&path, [key; 32]).unwrap();
    KeyVaultConfig::File { path }
}

fn envelope(dir: &Path, key: u8) -> Arc<Envelope> {
    Arc::new(Envelope::new(
        build_key_vault(&vault(dir, key)),
        Arc::new(MemoryDekStore::default()),
    ))
}

fn memory() -> Arc<dyn Storage> {
    Arc::new(OpendalStorage::memory().unwrap())
}

/// An installation in `dir`: a SQLite file, encrypted footage on one disk
/// and a replica on another.
fn installation(dir: &Path) -> FalconConfig {
    let mut cfg = testkit::ConfigBuilder::in_memory()
        .storage_filesystem(dir.join("server/segments"))
        .database_url(format!(
            "sqlite://{}?mode=rwc",
            dir.join("server/falcon.sqlite").display()
        ))
        .build();
    std::fs::create_dir_all(dir.join("server")).unwrap();
    cfg.storage.encryption.enabled = true;
    cfg.storage.encryption.key_vault = vault(dir, 1);
    cfg.storage.replicas = vec![StorageBackendConfig::Filesystem {
        root: dir.join("replica"),
    }];
    cfg
}

/// A server recording through the real storage stack.
struct Server {
    cfg: FalconConfig,
    pool: Pool,
    repos: Repositories,
    media: Arc<ChunkStore>,
    camera: CameraId,
    replicas: Vec<falcon_record::ReplicaTarget>,
}

impl Server {
    async fn start(cfg: &FalconConfig) -> Self {
        let (pool, repos) = connect(cfg).await.unwrap();
        let stack = crate::wiring::build_storage(cfg, &repos).await.unwrap();
        let camera = CameraId::new();
        repos
            .cameras
            .create(&Camera {
                id: camera,
                name: camera.to_string(),
                url: "rtsp://".into(),
                transport: "tcp".into(),
                state: CameraState::Disabled,
                state_detail: None,
                created_at: at(0),
                updated_at: at(0),
            })
            .await
            .unwrap();
        Self {
            cfg: cfg.clone(),
            pool,
            repos,
            media: stack.media,
            camera,
            replicas: stack.replicas,
        }
    }

    /// Record one sealed chunk of two fragments, and its init segment.
    async fn record(&self) -> String {
        self.record_at(Timestamp::now()).await
    }

    async fn record_at(&self, start: Timestamp) -> String {
        let chunk = self.begin_at(start).await;
        self.fragment(&chunk, 2).await;
        self.seal(&chunk).await;
        chunk
    }

    /// Begin a recording, whose first chunk is left open with one fragment.
    async fn begin(&self) -> String {
        self.begin_at(Timestamp::now()).await
    }

    async fn begin_at(&self, start: Timestamp) -> String {
        let camera = self.camera;
        let recording = self.repos.recordings.start(camera, start).await.unwrap().id;
        let dir = format!("cameras/{camera}/recording-{recording}");
        let init = StorageKey::new(format!("{dir}/init.m4s")).unwrap();
        let body = Bytes::from_static(b"init");
        self.media
            .put_object(&init, camera, body, ContentType::octet_stream())
            .await
            .unwrap();
        self.repos
            .recordings
            .set_init_key(recording, init.as_str())
            .await
            .unwrap();
        let name = format!("{dir}/chunk-1.chunk");
        self.repos
            .chunks
            .open(&Chunk {
                storage_key: name.clone(),
                recording_id: recording,
                camera_id: camera,
                started_at: start,
                ended_at: start,
                size_bytes: 0,
                state: ChunkState::Open,
                motion: false,
                tier: ChunkTier::Pending,
            })
            .await
            .unwrap();
        let key = StorageKey::new(&*name).unwrap();
        self.media.begin(&key).await.unwrap();
        self.fragment(&name, 1).await;
        name
    }

    async fn fragment(&self, chunk: &str, sequence: u64) {
        let row = self.repos.chunks.get(chunk).await.unwrap().unwrap();
        let key = StorageKey::new(chunk).unwrap();
        let body = Bytes::from(format!("fragment {sequence}"));
        let range = self.media.append(&key, self.camera, body).await.unwrap();
        self.repos
            .segments
            .insert(&Segment {
                id: SegmentId::new(),
                recording_id: row.recording_id,
                camera_id: self.camera,
                sequence,
                started_at: row.started_at,
                duration_seconds: 2.0,
                size_bytes: range.len,
                storage_key: chunk.into(),
                byte_offset: range.offset,
                content_type: "video/iso.segment".into(),
                is_keyframe_aligned: true,
            })
            .await
            .unwrap();
    }

    /// Seal every open chunk as the server does.
    async fn seal(&self, chunk: &str) {
        let (chunks, segments) = (self.repos.chunks.as_ref(), self.repos.segments.as_ref());
        let recordings = self.repos.recordings.as_ref();
        falcon_record::retry_unowned_chunks(&self.media, chunks, segments, recordings)
            .await
            .unwrap();
        let sealed = chunks.get(chunk).await.unwrap().unwrap();
        assert_eq!(sealed.state, ChunkState::Sealed);
    }

    /// Record a chunk as versions before chunks carried an index did.
    async fn record_unindexed(&self) -> String {
        let chunk = self.begin().await;
        self.fragment(&chunk, 2).await;
        self.seal_unindexed(&chunk).await;
        chunk
    }

    /// Seal a chunk as versions before chunks carried an index did.
    async fn seal_unindexed(&self, chunk: &str) {
        let size = self.media.seal(&StorageKey::new(chunk).unwrap()).await;
        let end = Timestamp::now();
        self.repos
            .chunks
            .seal(chunk, end, size.unwrap(), false)
            .await
            .unwrap();
    }

    /// What a viewer gets of a chunk: its recording's init segment, then
    /// each fragment its rows name.
    async fn play(&self, chunk: &str) -> Vec<String> {
        let footage = self.repos.chunks.footage(chunk).await.unwrap().unwrap();
        let camera = footage.chunk.camera_id;
        let init = StorageKey::new(footage.recording.init_storage_key.unwrap()).unwrap();
        let mut played = vec![self.media.get_object(&init, camera).await.unwrap()];
        let key = StorageKey::new(chunk).unwrap();
        for segment in footage.segments {
            let range = FragmentRange {
                offset: segment.byte_offset,
                len: segment.size_bytes,
            };
            let read = self.media.read_fragment(&key, camera, range).await;
            played.push(read.unwrap());
        }
        let text = |bytes: Bytes| String::from_utf8(bytes.to_vec()).unwrap();
        played.into_iter().map(text).collect()
    }

    /// Store a still frame as analysis does.
    async fn picture(&self) -> StillRow {
        let id = StillId::new();
        let row = StillRow {
            id,
            camera_id: self.camera,
            kind: StillKind::Snapshot,
            review_item_id: None,
            label: None,
            started_at: Timestamp::now(),
            ended_at: Timestamp::now(),
            width: 1,
            height: 1,
            tiles: None,
            storage_key: StillRow::key(self.camera, id),
            size_bytes: JPEG.len() as u64,
        };
        let jpeg = Bytes::from_static(JPEG);
        self.stills().put(&row, jpeg).await.unwrap();
        row
    }

    fn stills(&self) -> MediaStills {
        MediaStills::new(self.media.clone(), self.repos.stills.clone())
    }

    /// Delete a chunk as retention does.
    async fn expire(&self, chunk: &str) {
        let key = StorageKey::new(chunk).unwrap();
        self.media.delete(&key).await.unwrap();
        self.repos.chunks.delete(chunk).await.unwrap();
    }

    async fn snapshot(&self) {
        self.snapshot_at(Timestamp::now()).await;
    }

    async fn snapshot_at(&self, now: Timestamp) {
        let archive = Archive::new(
            self.media.storage().clone(),
            crate::keys::envelope(&self.cfg, &self.repos),
        );
        let config = SnapshotConfig::default();
        Snapshotter::new(
            self.pool.clone(),
            archive,
            config,
            &self.cfg.storage.spool_dir,
        )
        .tick(now)
        .await
        .unwrap();
    }

    /// Replicate until nothing is owed, then stop.
    async fn replicate_and_stop(self) {
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
        let shutdown = GracefulShutdown::new();
        let location = self.replicas[0].location.clone();
        let handles = crate::wiring::spawn_replicators(
            self.replicas.clone(),
            &self.media,
            &self.repos,
            &bus,
            &WallClock::shared(),
            &shutdown,
        );
        let owed = async || {
            let status = self.repos.replication.status(&location).await.unwrap();
            status.oldest_queued_at.is_some()
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            while owed().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        shutdown.trigger();
        falcon_core::await_with_timeout(handles, Duration::from_secs(10)).await;
        self.pool.shutdown(true).await;
    }
}

async fn verify(cfg: &FalconConfig, read: bool) -> Report {
    execute(cfg, &BackupCommand::Verify(VerifyArgs { read }))
        .await
        .unwrap()
}

async fn restore(cfg: &FalconConfig, args: RestoreArgs) -> Result<Report> {
    execute(cfg, &BackupCommand::Restore(args)).await
}

fn footage_only() -> RestoreArgs {
    RestoreArgs {
        footage_only: true,
        ..RestoreArgs::default()
    }
}

/// Lose the database and the primary store.
fn lose_the_server(dir: &Path) {
    std::fs::rename(dir.join("server"), dir.join("lost")).unwrap();
}

const PLAYED: [&str; 3] = ["init", "fragment 1", "fragment 2"];

/// Whether two backups' files are byte for byte the same.
fn same(a: &Path, b: &Path) -> bool {
    std::fs::read(a).unwrap() == std::fs::read(b).unwrap()
}

/// A file split over parts comes back whole, and no byte of it is readable
/// in the store.
#[tokio::test]
async fn a_snapshot_comes_back_as_it_went() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("db");
    let body: Vec<u8> = b"plaintext!".repeat(10);
    for (len, parts) in [(0, 0), (32, 1), (33, 2), (96, 3), (100, 4)] {
        std::fs::write(&file, &body[..len]).unwrap();
        let storage = memory();
        let archive = Archive::new(storage.clone(), envelope(dir.path(), 1));
        let name = archive.write_parts(&file, at(0), 32).await.unwrap();
        let opened = archive.newest().await.unwrap().unwrap();
        assert_eq!(opened.name, name);
        assert_eq!(opened.manifest.parts, parts);
        let mut out = Vec::new();
        archive.extract(&opened, &mut out).await.unwrap();
        assert_eq!(out, &body[..len]);
        for object in storage.list(String::new(), None, 100).await.unwrap() {
            let sealed = storage.get(&object.key).await.unwrap();
            assert!(!sealed.windows(9).any(|w| w == b"plaintext"));
        }
    }
}

/// A snapshot still arriving is passed over for the one before it, and one
/// under another master key says so.
#[tokio::test]
async fn the_newest_whole_snapshot_is_used() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("db");
    std::fs::write(&file, [7; 100]).unwrap();
    let storage = memory();
    let archive = Archive::new(storage.clone(), envelope(dir.path(), 1));
    let older = archive.write_parts(&file, at(0), 32).await.unwrap();
    let newer = archive.write_parts(&file, at(60), 32).await.unwrap();
    assert_eq!(archive.newest().await.unwrap().unwrap().name, newer);
    let part = StorageKey::new(format!("database/{newer}/part-00002")).unwrap();
    storage.delete(&part).await.unwrap();
    assert_eq!(archive.newest().await.unwrap().unwrap().name, older);

    let error = Archive::new(storage, envelope(dir.path(), 2))
        .newest()
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.downcast_ref(),
            Some(EncryptionError::ForeignSnapshot { .. })
        ),
        "{error:#}"
    );
}

/// The task takes a snapshot when the last is an interval old, keeps as many
/// as asked, clears what a crash left, and takes one at once when the master
/// key changed.
#[tokio::test]
async fn snapshots_are_taken_on_schedule_and_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let (pool, _) = connect(&installation(dir.path())).await.unwrap();
    let storage = memory();
    let interval = Duration::from_secs(3600);
    let task = |key| {
        let config = SnapshotConfig {
            enabled: true,
            interval,
            keep: 2,
        };
        let archive = Archive::new(storage.clone(), envelope(dir.path(), key));
        Snapshotter::new(pool.clone(), archive, config, dir.path())
    };
    let names = async || {
        let found = Archive::new(storage.clone(), envelope(dir.path(), 1))
            .list()
            .await
            .unwrap();
        found.into_iter().map(|f| f.name).collect::<Vec<_>>()
    };
    let torn = StorageKey::new("database/20200101T000000Z-0/part-00000").unwrap();
    storage
        .put(&torn, Bytes::from("x"), ContentType::octet_stream())
        .await
        .unwrap();

    assert_eq!(task(1).tick(at(0)).await.unwrap(), interval);
    let first = names().await;
    assert_eq!(first.len(), 1, "{first:?}");
    let left = task(1).tick(at(600)).await.unwrap();
    assert_eq!(left, Duration::from_secs(3000));
    assert_eq!(names().await, first);
    task(1).tick(at(3600)).await.unwrap();
    task(1).tick(at(7200)).await.unwrap();
    let kept = names().await;
    assert_eq!(kept.len(), 2);
    assert!(!kept.contains(&first[0]));
    assert!(!dir.path().join("db-snapshot").exists(), "staging is gone");

    assert_eq!(task(2).tick(at(7260)).await.unwrap(), interval);
    assert_eq!(names().await[0], kept[1]);
}

/// A snapshot that fails is retried soon and degrades
/// `storage:snapshots` until one succeeds.
#[tokio::test]
async fn a_failing_snapshot_degrades_health() {
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(4));
    let mut events = bus.subscribe();
    let health = HealthSignal::new("storage:snapshots", bus.clone());
    let hour = Duration::from_secs(3600);
    let wait = report(Err(eyre!("no key")), &health, hour);
    assert_eq!(wait, Duration::from_secs(300));
    assert!(health.is_degraded());
    assert_eq!(report(Ok(hour), &health, hour), hour);
    assert!(!health.is_degraded());
    assert!(events.next().await.is_some());
}

/// Snapshots need a SQLite file, a replica to go to and to be on.
#[tokio::test]
async fn snapshots_run_only_where_they_can_help() {
    let dir = tempfile::tempdir().unwrap();
    let on = installation(dir.path());
    let mut off = on.clone();
    off.storage.snapshots.enabled = false;
    let mut alone = on.clone();
    alone.storage.replicas.clear();
    let mut volatile = on.clone();
    volatile.storage.primary = StorageBackendConfig::Memory;
    let mut unfiled = on.clone();
    unfiled.database.url = "sqlite::memory:".into();
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let repos = Repositories::from_pool(pool.clone());
    let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(4));
    let clock: Arc<dyn Clock> = WallClock::shared();
    for (cfg, runs) in [
        (on, true),
        (off, false),
        (alone, false),
        (volatile, false),
        (unfiled, false),
    ] {
        let shutdown = GracefulShutdown::new();
        let storage = memory();
        let task = spawn_snapshotter(&cfg, &pool, &storage, &repos, &bus, &clock, &shutdown);
        assert_eq!(task.is_some(), runs, "{:?}", cfg.storage.primary);
        shutdown.trigger();
        falcon_core::await_with_timeout(task, Duration::from_secs(10)).await;
    }
}

/// The server is lost with its database and disk; the replica rebuilds both,
/// and the footage reads back.
#[tokio::test]
async fn a_lost_server_is_rebuilt_from_its_replica() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    let chunk = server.record().await;
    let picture = server.picture().await;
    let lost = server.picture().await;
    server.snapshot().await;
    let late = server.record().await;
    server.replicate_and_stop().await;
    let before = verify(&cfg, true).await;
    assert!(before.complete, "{:#?}", before.lines);

    lose_the_server(dir.path());
    // A picture the replica lost is no lost footage.
    std::fs::remove_file(dir.path().join("replica").join(&lost.storage_key)).unwrap();
    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(report.complete, "{:#?}", report.lines);
    let restored = |root: &str, key: &str| dir.path().join(root).join("segments").join(key);
    assert!(same(&restored("server", &chunk), &restored("lost", &chunk)));
    // Recorded after the snapshot, which does not list it.
    assert!(same(&restored("server", &late), &restored("lost", &late)));
    let text = report.lines.join("\n");
    assert!(text.contains("added 1 chunk(s)"), "{text}");
    assert!(!text.contains("left there"), "{text}");

    let after = verify(&cfg, true).await;
    assert!(after.complete, "{:#?}", after.lines);
    // A server starts on it: every store is the restored database's.
    let server = Server::start(&cfg).await;
    for store in server.media.identities().iter() {
        store.check().await.unwrap();
    }
    assert_eq!(server.play(&chunk).await, PLAYED);
    assert_eq!(server.play(&late).await, PLAYED);
    let opened = server.stills().open(&picture).await.unwrap();
    assert_eq!(opened.as_deref(), Some(JPEG));
    assert_eq!(server.stills().open(&lost).await.unwrap(), None);
    server.record().await;
    server.replicate_and_stop().await;
    assert!(verify(&cfg, true).await.complete);

    let again = restore(&cfg, RestoreArgs::default()).await.unwrap_err();
    assert!(again.to_string().contains("--footage-only"), "{again}");
}

/// Snapshots that stopped while the server went on recording fail the check.
/// One that is old only because the server died with it does not: it still
/// covers what the restored database lists.
#[tokio::test]
async fn a_replica_whose_snapshots_stopped_is_not_complete() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let then = Timestamp::now() - SignedDuration::from_hours(240);
    let server = Server::start(&cfg).await;
    server.record_at(then).await;
    server.snapshot_at(then).await;
    server.record_at(then + SignedDuration::from_hours(1)).await;
    server.replicate_and_stop().await;
    let within = verify(&cfg, false).await;
    assert!(within.complete, "{:#?}", within.lines);

    let server = Server::start(&cfg).await;
    server.record_at(then + SignedDuration::from_hours(3)).await;
    server.replicate_and_stop().await;
    let stopped = verify(&cfg, false).await;
    assert!(!stopped.complete, "{:#?}", stopped.lines);
    let text = stopped.lines.join("\n");
    assert!(text.contains("storage.snapshots.interval"), "{text}");

    lose_the_server(dir.path());
    assert!(
        restore(&cfg, RestoreArgs::default())
            .await
            .unwrap()
            .complete
    );
    let restored = verify(&cfg, false).await;
    assert!(restored.complete, "{:#?}", restored.lines);
}

/// A snapshot dated ahead of the clock hides how old the others are, and a
/// restore would take it before them.
#[tokio::test]
async fn a_snapshot_dated_ahead_fails_the_check() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    server
        .snapshot_at(Timestamp::now() + SignedDuration::from_hours(48))
        .await;
    server.replicate_and_stop().await;
    let ahead = verify(&cfg, false).await;
    assert!(!ahead.complete, "{:#?}", ahead.lines);
}

/// What retention deleted after the snapshot is listed as missing, since a
/// replica cannot tell it from a loss; the report says it may be that.
#[tokio::test]
async fn footage_expired_since_the_snapshot_is_explained() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    let expired = server.record().await;
    server.record().await;
    server.snapshot().await;
    server.expire(&expired).await;
    server.replicate_and_stop().await;
    lose_the_server(dir.path());

    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(!report.complete);
    let text = report.lines.join("\n");
    assert!(text.contains(&expired), "{text}");
    assert!(text.contains("retention"), "{text}");
}

/// Only the primary disk was lost: the database stays, and the disk fills
/// again. A primary that still holds footage nobody vouched for is left
/// alone until it is adopted.
#[tokio::test]
async fn a_replaced_primary_disk_is_refilled() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    let chunk = server.record().await;
    server.replicate_and_stop().await;
    let segments = dir.path().join("server/segments");
    std::fs::remove_dir_all(&segments).unwrap();
    let stray = segments.join("cameras/x/y.chunk");
    std::fs::create_dir_all(stray.parent().unwrap()).unwrap();
    std::fs::write(&stray, "someone's").unwrap();
    let refused = restore(&cfg, footage_only()).await.unwrap_err().to_string();
    assert!(refused.contains("falcon store adopt"), "{refused}");
    assert!(!segments.join(&chunk).exists());

    std::fs::remove_dir_all(&segments).unwrap();
    let report = restore(&cfg, footage_only()).await.unwrap();
    assert!(report.complete, "{:#?}", report.lines);
    assert!(segments.join(&chunk).exists());
}

/// Verification names what a replica lost, cut short or cannot open, counts
/// what is still queued as queued, and restoring reports the loss too.
#[tokio::test]
async fn verification_finds_what_a_replica_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    let missing = server.record().await;
    let cut = server.record().await;
    let altered = server.record().await;
    let queued = verify(&cfg, false).await;
    assert!(!queued.complete, "there is no snapshot yet");
    assert_eq!(
        queued
            .lines
            .iter()
            .filter(|l| l.contains("chunk-1"))
            .count(),
        0,
        "{:#?}",
        queued.lines
    );
    server.snapshot().await;
    server.replicate_and_stop().await;
    assert!(verify(&cfg, true).await.complete);

    let replica = dir.path().join("replica");
    std::fs::remove_file(replica.join(&missing)).unwrap();
    let body = std::fs::read(replica.join(&cut)).unwrap();
    std::fs::write(replica.join(&cut), &body[1..]).unwrap();
    let mut body = std::fs::read(replica.join(&altered)).unwrap();
    body[60] ^= 1;
    std::fs::write(replica.join(&altered), body).unwrap();
    let found = |report: &Report, key: &str| report.lines.iter().any(|l| l.contains(key));
    let listed = verify(&cfg, false).await;
    assert!(!listed.complete);
    assert!(found(&listed, &missing) && found(&listed, &cut));
    assert!(!found(&listed, &altered), "only --read opens footage");
    assert!(found(&verify(&cfg, true).await, &altered));

    lose_the_server(dir.path());
    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(!report.complete);
    assert!(found(&report, &missing) && found(&report, &cut));
    assert!(dir.path().join("server/segments").join(&altered).exists());
}

/// A damaged newest snapshot is reported, never restored; the server takes
/// another at once, and the operator may name the one to go back to.
#[tokio::test]
async fn a_damaged_snapshot_is_replaced_and_passed_over_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    server.record().await;
    server.snapshot().await;
    let archive = Archive::new(
        server.media.storage().clone(),
        crate::keys::envelope(&cfg, &server.repos),
    );
    let whole = archive.newest().await.unwrap().unwrap().name;
    let damaged = StorageKey::new("database/99990101T000000Z-0/manifest").unwrap();
    server
        .media
        .storage()
        .put(
            &damaged,
            Bytes::from(vec![1; 99]),
            ContentType::octet_stream(),
        )
        .await
        .unwrap();
    server.snapshot().await;
    assert_eq!(archive.list().await.unwrap().len(), 3);
    server.replicate_and_stop().await;
    assert!(!verify(&cfg, false).await.complete);

    lose_the_server(dir.path());
    let error = restore(&cfg, RestoreArgs::default()).await.unwrap_err();
    assert!(error.to_string().contains(&whole), "{error}");
    assert!(!dir.path().join("server/falcon.sqlite").exists());
    let named = RestoreArgs {
        snapshot: Some(whole),
        ..RestoreArgs::default()
    };
    assert!(restore(&cfg, named).await.unwrap().complete);
}

/// With several replicas the source is named, and one that is not
/// configured is refused.
#[tokio::test]
async fn the_replica_to_restore_from_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = installation(dir.path());
    let from = |store: &str| RestoreArgs {
        from: Some(store.into()),
        ..RestoreArgs::default()
    };
    let error = restore(&cfg, from("fs:/elsewhere")).await.unwrap_err();
    assert!(error.to_string().contains("no replica"), "{error}");
    cfg.storage.replicas.push(StorageBackendConfig::Filesystem {
        root: dir.path().join("second"),
    });
    let error = restore(&cfg, RestoreArgs::default()).await.unwrap_err();
    assert!(error.to_string().contains("--from"), "{error}");
    cfg.storage.replicas.clear();
    assert!(restore(&cfg, RestoreArgs::default()).await.is_err());
    assert!(!verify(&cfg, false).await.complete);
}

/// PostgreSQL has its own tools: restoring its database is refused with the
/// way to restore the footage.
#[tokio::test]
async fn a_postgres_database_is_not_restored() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = installation(dir.path());
    cfg.database.url = "postgres://falcon@db/falcon".into();
    let error = restore(&cfg, RestoreArgs::default()).await.unwrap_err();
    assert!(error.to_string().contains("--footage-only"), "{error}");
}

/// The gap between two snapshots is bounded by the interval even when the
/// clock steps back, and the one just taken is never the one pruned.
#[tokio::test]
async fn a_snapshot_from_the_future_does_not_stop_the_schedule() {
    let dir = tempfile::tempdir().unwrap();
    let (pool, _) = connect(&installation(dir.path())).await.unwrap();
    let storage = memory();
    let archive = || Archive::new(storage.clone(), envelope(dir.path(), 1));
    let config = SnapshotConfig {
        keep: 1,
        ..SnapshotConfig::default()
    };
    let interval = config.interval;
    let task = Snapshotter::new(pool, archive(), config, dir.path());
    task.tick(at(0) + SignedDuration::from_hours(48))
        .await
        .unwrap();
    assert_eq!(task.tick(at(0)).await.unwrap(), interval);
    assert_eq!(archive().list().await.unwrap().len(), 1);
    let kept = archive().newest().await.unwrap().unwrap();
    assert_eq!(kept.manifest.created_at, at(0));
}

/// The chunk being written when the snapshot was taken comes back with every
/// fragment, not only those the snapshot lists, and is not marked for
/// recovery. What only the lost database knew of the later footage is
/// settled for keeping it, and running the restore again changes nothing.
#[tokio::test]
async fn footage_from_after_the_snapshot_is_added_once() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    let open = server.begin().await;
    server.snapshot().await;
    server.fragment(&open, 2).await;
    server.seal(&open).await;
    let late = server.record().await;
    server.replicate_and_stop().await;
    lose_the_server(dir.path());

    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(report.complete, "{:#?}", report.lines);
    let text = report.lines.join("\n");
    assert!(text.contains("added 2 chunk(s)"), "{text}");
    assert!(text.contains("hold"), "{text}");
    let rows = async || {
        let (pool, repos) = connect(&cfg).await.unwrap();
        let mut rows = Vec::new();
        for chunk in [&open, &late] {
            rows.push(repos.chunks.footage(chunk).await.unwrap().unwrap());
        }
        assert!(repos.chunks.list_open(10).await.unwrap().is_empty());
        pool.shutdown(true).await;
        rows
    };
    let first = rows().await;
    for footage in &first {
        assert_eq!(footage.chunk.state, ChunkState::Sealed);
        assert_eq!(footage.chunk.tier, ChunkTier::Event);
        assert!(footage.chunk.motion);
    }

    let again = restore(&cfg, footage_only()).await.unwrap();
    assert!(again.complete, "{:#?}", again.lines);
    let text = again.lines.join("\n");
    assert!(text.contains("copied 0 object(s)"), "{text}");
    assert!(!text.contains("added"), "{text}");
    assert_eq!(rows().await, first);

    // Cut short after its rows were written, a restore ends the next time.
    let copied = dir.path().join("server/segments").join(&late);
    std::fs::remove_file(&copied).unwrap();
    assert!(restore(&cfg, footage_only()).await.unwrap().complete);
    let server = Server::start(&cfg).await;
    assert_eq!(server.play(&open).await, PLAYED);
    assert_eq!(server.play(&late).await, PLAYED);
    let verified = verify(&cfg, true).await;
    assert!(verified.complete, "{:#?}", verified.lines);
}

/// Footage deleted after the snapshot is gone from the replica, and stays
/// gone. So does footage whose deletion the database still owed the
/// replica. A deletion that neither the replica nor the snapshot heard of is
/// not known to anyone: that footage comes back, for retention to judge
/// again.
#[tokio::test]
async fn deleted_footage_stays_deleted_where_anything_knows_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    let owed = server.record().await;
    let unheard = server.record().await;
    server.replicate_and_stop().await;
    let server = Server::start(&cfg).await;
    server.expire(&owed).await;
    server.snapshot().await;
    // The snapshot reaches the replica, the deletion before it does not.
    let [from, to] = ["server/segments/database", "replica/database"].map(|p| dir.path().join(p));
    for snapshot in std::fs::read_dir(from).unwrap() {
        let snapshot = snapshot.unwrap();
        let to = to.join(snapshot.file_name());
        std::fs::create_dir_all(&to).unwrap();
        for part in std::fs::read_dir(snapshot.path()).unwrap() {
            let part = part.unwrap();
            std::fs::copy(part.path(), to.join(part.file_name())).unwrap();
        }
    }
    server.expire(&unheard).await;
    server.pool.shutdown(true).await;
    let restored = |key: &str| dir.path().join("server/segments").join(key).exists();
    lose_the_server(dir.path());
    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(report.complete, "{:#?}", report.lines);
    let text = report.lines.join("\n");
    assert!(text.contains("1 chunk(s) in"), "{text}");
    assert!(text.contains("not brought back"), "{text}");
    assert!(!restored(&owed) && restored(&unheard));

    // Both deletions reach the replica, then the server is lost again.
    let server = Server::start(&cfg).await;
    server.record().await;
    let due = Timestamp::now() + Duration::from_secs(7200);
    server.snapshot_at(due).await;
    let late = server.record().await;
    let kept = server.record().await;
    server.replicate_and_stop().await;
    let server = Server::start(&cfg).await;
    server.expire(&late).await;
    server.replicate_and_stop().await;
    std::fs::remove_dir_all(dir.path().join("lost")).unwrap();
    lose_the_server(dir.path());
    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(report.complete, "{:#?}", report.lines);
    assert!(!restored(&owed) && !restored(&late) && restored(&kept));
}

/// An installation upgraded in place keeps the chunks it has, which carry no
/// index: they verify and play, and a restore copies those the snapshot
/// lists. Only one recorded since the snapshot cannot be added, and the
/// restore says so.
#[tokio::test]
async fn chunks_from_before_indexes_go_on_working() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    let listed = server.record_unindexed().await;
    server.snapshot().await;
    let unlisted = server.record_unindexed().await;
    let upgraded = server.record().await;
    assert_eq!(server.play(&listed).await, PLAYED);
    server.replicate_and_stop().await;
    let verified = verify(&cfg, true).await;
    assert!(verified.complete, "{:#?}", verified.lines);

    lose_the_server(dir.path());
    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(report.complete, "{:#?}", report.lines);
    let text = report.lines.join("\n");
    assert!(text.contains("1 chunk(s) in"), "{text}");
    assert!(text.contains("carry no index"), "{text}");
    let server = Server::start(&cfg).await;
    assert_eq!(server.play(&listed).await, PLAYED);
    assert_eq!(server.play(&upgraded).await, PLAYED);
    assert_eq!(server.repos.chunks.get(&unlisted).await.unwrap(), None);
    server.expire(&listed).await;
    assert!(!dir.path().join("server/segments").join(&listed).exists());
}

/// Footage sealed under a data key made after the snapshot is reported as
/// such: a camera added since has only those.
#[tokio::test]
async fn footage_under_later_data_keys_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    server.snapshot().await;
    server.replicate_and_stop().await;
    let server = Server::start(&cfg).await;
    let late = server.record().await;
    server.replicate_and_stop().await;
    lose_the_server(dir.path());

    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(report.complete, "{:#?}", report.lines);
    let text = report.lines.join("\n");
    assert!(text.contains("data keys made after the backup"), "{text}");
    assert!(!dir.path().join("server/segments").join(&late).exists());
}

/// Without encryption the footage of a camera added after the snapshot is
/// whole, but nothing says where the camera is: it is added once the camera
/// is back under its id.
#[tokio::test]
async fn footage_of_a_later_camera_waits_for_the_camera() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = installation(dir.path());
    cfg.storage.encryption.enabled = false;
    let server = Server::start(&cfg).await;
    server.snapshot().await;
    server.replicate_and_stop().await;
    let server = Server::start(&cfg).await;
    let camera = server.camera;
    let row = server.repos.cameras.get(camera).await.unwrap().unwrap();
    let late = server.record().await;
    server.replicate_and_stop().await;
    lose_the_server(dir.path());

    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    let text = report.lines.join("\n");
    assert!(text.contains(&camera.to_string()), "{text}");
    assert!(text.contains("config import"), "{text}");

    let server = Server::start(&cfg).await;
    server.repos.cameras.create(&row).await.unwrap();
    server.pool.shutdown(true).await;
    let report = restore(&cfg, footage_only()).await.unwrap();
    assert!(report.complete, "{:#?}", report.lines);
    let server = Server::start(&cfg).await;
    assert_eq!(server.play(&late).await, PLAYED);
}

/// An index that was altered is never believed: verification finds it while
/// the server lives, and a restore leaves its chunk out, says which it is
/// and is not complete.
#[tokio::test]
async fn an_altered_index_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    // The day's data key is made with its first footage.
    server.record().await;
    server.snapshot().await;
    let late = server.record().await;
    server.replicate_and_stop().await;
    let stored = dir.path().join("replica").join(&late);
    let mut body = std::fs::read(&stored).unwrap();
    // The last byte the seal covers: what follows is the length and magic.
    let at = body.len() - 13;
    body[at] ^= 1;
    std::fs::write(&stored, body).unwrap();
    let verified = verify(&cfg, true).await;
    assert!(!verified.complete, "{:#?}", verified.lines);

    lose_the_server(dir.path());
    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(!report.complete);
    let named = report.lines.iter().any(|line| line.contains(&late));
    assert!(named, "{:#?}", report.lines);
    assert!(!dir.path().join("server/segments").join(&late).exists());
}

/// A fragment whose row could not be written leaves bytes in its chunk that
/// no row names, and the recorder goes on in the same chunk. The rest plays,
/// so verification accepts the chunk and a restore brings it back.
#[tokio::test]
async fn a_chunk_with_an_unindexed_fragment_in_it_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    // The day's data key is made with its first footage.
    server.record().await;
    server.snapshot().await;
    let late = server.begin().await;
    let unnamed = Bytes::from_static(b"its row was not written");
    let key = StorageKey::new(&*late).unwrap();
    let camera = server.camera;
    server.media.append(&key, camera, unnamed).await.unwrap();
    server.fragment(&late, 3).await;
    server.seal(&late).await;
    let played = server.play(&late).await;
    assert_eq!(played, ["init", "fragment 1", "fragment 3"]);
    server.replicate_and_stop().await;
    let verified = verify(&cfg, true).await;
    assert!(verified.complete, "{:#?}", verified.lines);

    lose_the_server(dir.path());
    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(report.complete, "{:#?}", report.lines);
    let server = Server::start(&cfg).await;
    assert_eq!(server.play(&late).await, played);
    let verified = verify(&cfg, true).await;
    assert!(verified.complete, "{:#?}", verified.lines);
}

/// Put `to` in the place of `from`, of the same length, throughout the
/// replica's copy of `chunk`, which is not encrypted.
fn alter(dir: &Path, chunk: &str, from: &str, to: &str) {
    assert_eq!(from.len(), to.len(), "the size gives nothing away");
    let path = dir.join("replica").join(chunk);
    let mut body = std::fs::read(&path).unwrap();
    let mut found = false;
    for at in 0..=body.len() - from.len() {
        if body[at..].starts_with(from.as_bytes()) {
            body[at..at + from.len()].copy_from_slice(to.as_bytes());
            found = true;
        }
    }
    assert!(found, "{from} is in {chunk}");
    std::fs::write(&path, body).unwrap();
}

/// Without encryption an altered index opens. Verification judges what it
/// says as a restore does, while the server still has the footage.
#[tokio::test]
async fn verification_refuses_the_indexes_a_restore_would() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = installation(dir.path());
    cfg.storage.encryption.enabled = false;
    let server = Server::start(&cfg).await;
    let sound = server.record().await;
    server.snapshot().await;
    let overlapping = server.record().await;
    let malformed = server.record().await;
    let foreign = server.record().await;
    let segments = &server.repos.segments;
    let first = segments.list_for_chunk(&sound).await.unwrap();
    let own = segments.list_for_chunk(&foreign).await.unwrap();
    server.replicate_and_stop().await;
    alter(dir.path(), &overlapping, r#""size":10"#, r#""size":99"#);
    alter(dir.path(), &malformed, r#""fragments""#, r#""fragmentz""#);
    let [other, id] = [&first, &own].map(|rows| rows[0].id.to_string());
    // This one names a fragment of the sound chunk.
    alter(dir.path(), &foreign, &id, &other);

    let named = |report: &Report, key: &str| report.lines.iter().any(|l| l.contains(key));
    let judged = |report: &Report| {
        [&overlapping, &malformed, &foreign].map(|key| named(report, key)) == [true; 3]
            && !named(report, &sound)
    };
    let verified = verify(&cfg, true).await;
    assert!(!verified.complete);
    assert!(judged(&verified), "{:#?}", verified.lines);
    lose_the_server(dir.path());
    let restored = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(!restored.complete);
    assert!(judged(&restored), "{:#?}", restored.lines);
}

/// Without encryption anyone who can write to the replica can write an
/// index. One that names another recording, another camera or an init key no
/// store takes costs its own chunk: the restore reports it and brings back
/// the rest, and so does the next one.
#[tokio::test]
async fn an_altered_index_costs_only_its_own_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = installation(dir.path());
    cfg.storage.encryption.enabled = false;
    let server = Server::start(&cfg).await;
    server.snapshot().await;
    let [recording, camera, absolute, theirs, sound] = [
        server.record().await,
        server.record().await,
        server.record().await,
        server.record().await,
        server.record().await,
    ];
    let own = server.camera.to_string();
    let row = server.repos.chunks.get(&recording).await.unwrap().unwrap();
    server.replicate_and_stop().await;
    let stranger = CameraId::new().to_string();
    let field = |name: &str, value: &str| format!(r#""{name}":"{value}"#);
    let change = |chunk: &str, name: &str, from: &str, to: &str| {
        alter(dir.path(), chunk, &field(name, from), &field(name, to));
    };
    let unheard = falcon_core::RecordingId::new().to_string();
    let named = row.recording_id.to_string();
    change(&recording, "recording", &named, &unheard);
    change(&camera, "camera", &own, &stranger);
    change(&absolute, "init_key", "cameras/", "/ameras/");
    let init = |camera: &str| format!("cameras/{camera}/");
    change(&theirs, "init_key", &init(&own), &init(&stranger));

    let altered = [&recording, &camera, &absolute, &theirs];
    let judged = |report: &Report| {
        let named = |key: &str| report.lines.iter().any(|line| line.contains(key));
        assert!(!report.complete);
        assert!(altered.iter().all(|key| named(key)), "{:#?}", report.lines);
        assert!(!named(&sound), "{:#?}", report.lines);
    };
    judged(&verify(&cfg, true).await);
    lose_the_server(dir.path());
    judged(&restore(&cfg, RestoreArgs::default()).await.unwrap());
    judged(&restore(&cfg, footage_only()).await.unwrap());

    let server = Server::start(&cfg).await;
    assert_eq!(server.play(&sound).await, PLAYED);
    for chunk in altered {
        assert_eq!(server.repos.chunks.get(chunk).await.unwrap(), None);
    }
    let unheard = unheard.parse().unwrap();
    let recordings = &server.repos.recordings;
    assert_eq!(recordings.get(unheard).await.unwrap(), None);
    drop(server);
    // Once the replica has no altered index, nothing is left of them.
    for chunk in altered {
        std::fs::remove_file(dir.path().join("replica").join(chunk)).unwrap();
    }
    let report = restore(&cfg, footage_only()).await.unwrap();
    assert!(report.complete, "{:#?}", report.lines);
}

/// A chunk the snapshot has as still being written comes back even when its
/// index cannot be used: it is copied, and the server seals the fragments
/// the snapshot lists. The restore says that, and does not count it among
/// what was left in the replica.
#[tokio::test]
async fn a_chunk_begun_before_the_snapshot_comes_back_without_its_index() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    let unindexed = server.begin().await;
    let damaged = server.begin().await;
    server.snapshot().await;
    server.fragment(&unindexed, 2).await;
    server.fragment(&damaged, 2).await;
    server.seal_unindexed(&unindexed).await;
    server.seal(&damaged).await;
    server.replicate_and_stop().await;
    let replica = dir.path().join("replica");
    let mut body = std::fs::read(replica.join(&damaged)).unwrap();
    // The last byte the seal covers: what follows is the length and magic.
    let at = body.len() - 13;
    body[at] ^= 1;
    std::fs::write(replica.join(&damaged), body).unwrap();
    std::fs::write(replica.join("cameras/stray"), "someone's").unwrap();

    lose_the_server(dir.path());
    let report = restore(&cfg, RestoreArgs::default()).await.unwrap();
    assert!(!report.complete, "a damaged index is a fault");
    let text = report.lines.join("\n");
    assert!(text.contains("2 chunk(s) in"), "{text}");
    assert!(text.contains("still being recorded"), "{text}");
    assert!(text.contains(&damaged), "{text}");
    assert!(!text.contains("not added"), "{text}");
    assert!(!text.contains("cannot be added"), "{text}");
    // Only what nobody knows stayed behind, and it is counted.
    assert!(text.contains("1 other object(s) in"), "{text}");
    let restored = |key: &str| dir.path().join("server/segments").join(key).exists();
    assert!(restored(&unindexed) && restored(&damaged));

    let server = Server::start(&cfg).await;
    server.seal(&damaged).await;
    for chunk in [&unindexed, &damaged] {
        assert_eq!(server.play(chunk).await, ["init", "fragment 1"]);
    }
}

/// What was read from one replica is owed to the others, which may never
/// have got it.
#[tokio::test]
async fn added_footage_is_owed_to_the_other_replicas() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = installation(dir.path());
    let server = Server::start(&cfg).await;
    server.record().await;
    server.snapshot().await;
    let late = server.record().await;
    server.replicate_and_stop().await;
    lose_the_server(dir.path());

    let second = StorageBackendConfig::Filesystem {
        root: dir.path().join("second"),
    };
    let first = location(&cfg.storage.replicas[0]).unwrap();
    let other = location(&second).unwrap();
    cfg.storage.replicas.push(second);
    let from = RestoreArgs {
        from: Some(first.clone()),
        ..RestoreArgs::default()
    };
    restore(&cfg, from).await.unwrap();
    let (_pool, repos) = connect(&cfg).await.unwrap();
    let owed = async |target: &str| repos.replication.owed(target, &late).await.unwrap();
    assert_eq!(owed(&other).await, Some(ReplicationOp::Copy));
    assert_eq!(owed(&first).await, None);
}
