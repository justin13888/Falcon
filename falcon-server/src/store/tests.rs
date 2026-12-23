#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};

use falcon_core::{CameraId, FalconConfig, RecordingId};
use falcon_db::{Chunk, ChunkState, ChunkTier, MockStoreIdentityRepo, Pool, Repositories};
use falcon_storage::{StoreIdentities, StoreLedger as _, StoreMismatch, StoreStatus};
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::command::{Report, StoreArgs, StoreCommand, configured, execute};
use super::*;

/// An installation with its database and one filesystem store in `dir`.
fn installation(dir: &Path, database: &str, store: &str) -> FalconConfig {
    let mut cfg = testkit::ConfigBuilder::in_memory()
        .storage_filesystem(dir.join(store))
        .build();
    cfg.database.url = format!("sqlite://{}?mode=rwc", dir.join(database).display());
    cfg
}

async fn repos(cfg: &FalconConfig) -> (Pool, Repositories) {
    let pool = Pool::connect(&cfg.database).await.unwrap();
    pool.migrate().await.unwrap();
    (pool.clone(), Repositories::from_pool(pool))
}

/// Check the store as a server start does, and return what it found.
async fn start(cfg: &FalconConfig) -> StoreStatus {
    let (pool, repos) = repos(cfg).await;
    let primary = &cfg.storage.primary;
    let reached = backend(cfg, primary).unwrap();
    let store = identity(cfg, primary, StoreRole::Primary, &reached, &repos)
        .unwrap()
        .unwrap();
    StoreIdentities::new(vec![store.clone()]).check_all().await;
    pool.shutdown(true).await;
    store.status()
}

/// Which store of a primary and a replica answers first.
#[derive(PartialEq)]
enum First {
    Primary,
    Replica,
}

/// Check every configured store as one process does, one after the other,
/// and return what each found in configuration order.
async fn start_all(cfg: &FalconConfig, first: First) -> Vec<StoreStatus> {
    let (pool, repos) = repos(cfg).await;
    let stores = configured(cfg, &repos).unwrap();
    let mut order: Vec<_> = stores.iter().collect();
    if first == First::Replica {
        order.reverse();
    }
    for store in order {
        let _ = store.check().await;
    }
    pool.shutdown(true).await;
    stores.iter().map(|store| store.status()).collect()
}

/// Copy the files of a store, markers and all, as seeding a replica does.
fn copy_store(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_store(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn adopt() -> StoreCommand {
    StoreCommand::Adopt(StoreArgs { store: None })
}

fn init() -> StoreCommand {
    StoreCommand::Init(StoreArgs { store: None })
}

async fn status(cfg: &FalconConfig) -> Report {
    execute(cfg, &StoreCommand::Status).await.unwrap()
}

fn footage(dir: &Path, store: &str, key: &str) -> PathBuf {
    let path = dir.join(store).join(key);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"footage").unwrap();
    path
}

/// The runbook for a restored database (issue #72): the snapshot copied
/// back does not match the store, `status` says so without touching it,
/// and `adopt` settles it with the footage kept.
#[tokio::test]
async fn a_restored_database_adopts_its_store() {
    let dir = tempfile::tempdir().unwrap();
    let live = installation(dir.path(), "live.sqlite", "segments");
    assert_eq!(start(&live).await, StoreStatus::Verified);
    std::fs::copy(
        dir.path().join("live.sqlite"),
        dir.path().join("restored.sqlite"),
    )
    .unwrap();
    assert_eq!(start(&live).await, StoreStatus::Verified);
    let kept = footage(dir.path(), "segments", "cameras/c/newer.chunk");

    let restored = installation(dir.path(), "restored.sqlite", "segments");
    let older = StoreMismatch::DatabaseOlder {
        database: 1,
        store: 2,
    };
    let report = status(&restored).await;
    assert!(!report.matched);
    assert!(report.text.contains(&older.to_string()), "{}", report.text);
    assert_eq!(start(&restored).await, StoreStatus::Refused(older));

    assert!(execute(&restored, &adopt()).await.unwrap().matched);
    assert!(kept.exists());
    assert_eq!(start(&restored).await, StoreStatus::Verified);
    let report = status(&restored).await;
    assert!(report.matched);
    assert!(
        report.text.starts_with("primary fs:/") && report.text.contains("verified"),
        "{}",
        report.text
    );
}

/// `init` replaces a wiped disk's record, and refuses one with footage.
#[tokio::test]
async fn a_wiped_disk_is_begun_again() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path(), "falcon.sqlite", "segments");
    assert!(status(&cfg).await.text.contains("new"));
    start(&cfg).await;
    std::fs::remove_dir_all(dir.path().join("segments")).unwrap();
    assert_eq!(
        start(&cfg).await,
        StoreStatus::Refused(StoreMismatch::Missing)
    );

    let key = "cameras/c/found.chunk";
    let found = footage(dir.path(), "segments", key);
    let refused = execute(&cfg, &init()).await.unwrap_err();
    assert!(format!("{refused:#}").contains("falcon store adopt"));
    std::fs::remove_file(&found).unwrap();
    execute(&cfg, &init()).await.unwrap();
    assert_eq!(start(&cfg).await, StoreStatus::Verified);
}

/// An installation from before markers keeps recording after an upgrade:
/// its chunk rows prove its store.
#[tokio::test]
async fn an_unmarked_store_is_known_by_its_chunk_rows() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path(), "falcon.sqlite", "segments");
    let camera = CameraId::new();
    let (pool, repos) = repos(&cfg).await;
    repos
        .cameras
        .create(&testkit::camera_row(camera, "front"))
        .await
        .unwrap();
    let recording = repos
        .recordings
        .start(camera, Timestamp::now())
        .await
        .unwrap();
    let prefix = format!("cameras/{camera}/segments/recording-{}", recording.id);
    let key = format!("{prefix}/chunk-00000000.chunk");
    let stranger = RecordingId::new();
    footage(
        dir.path(),
        "segments",
        &format!("cameras/{camera}/segments/recording-{stranger}/init.m4s"),
    );
    footage(dir.path(), "segments", &key);
    assert_eq!(
        start(&cfg).await,
        StoreStatus::Refused(StoreMismatch::UnknownFootage)
    );
    repos
        .chunks
        .open(&Chunk {
            storage_key: key,
            recording_id: recording.id,
            camera_id: camera,
            started_at: Timestamp::now(),
            ended_at: Timestamp::now(),
            size_bytes: 7,
            state: ChunkState::Open,
            motion: false,
            tier: ChunkTier::Pending,
        })
        .await
        .unwrap();
    pool.shutdown(true).await;
    assert_eq!(start(&cfg).await, StoreStatus::Verified);
}

/// A fallback used once keeps only init segments once its chunks expire:
/// the recordings' rows, which are never deleted, still prove it.
#[tokio::test]
async fn an_unmarked_store_is_known_by_its_init_segments() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = installation(dir.path(), "falcon.sqlite", "segments");
    let camera = CameraId::new();
    let (pool, repos) = repos(&cfg).await;
    repos
        .cameras
        .create(&testkit::camera_row(camera, "front"))
        .await
        .unwrap();
    let recording = repos
        .recordings
        .start(camera, Timestamp::now())
        .await
        .unwrap();
    pool.shutdown(true).await;
    let key = format!(
        "cameras/{camera}/segments/recording-{}/init.m4s",
        recording.id
    );
    footage(dir.path(), "segments", &key);
    assert_eq!(start(&cfg).await, StoreStatus::Verified);
}

/// A replica seeded by copying the primary carries the primary's marker.
/// The copy is refused, however fast it answers, and the primary keeps
/// recording.
#[tokio::test]
async fn a_copied_replica_does_not_displace_its_primary() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = installation(dir.path(), "falcon.sqlite", "segments");
    assert_eq!(start(&cfg).await, StoreStatus::Verified);
    let replica = dir.path().join("replica");
    copy_store(&dir.path().join("segments"), &replica);
    cfg.storage.replicas = vec![StorageBackendConfig::Filesystem { root: replica }];

    for _ in 0..2 {
        let found = start_all(&cfg, First::Replica).await;
        assert!(
            matches!(
                found.as_slice(),
                [
                    StoreStatus::Verified,
                    StoreStatus::Refused(StoreMismatch::Copied(_))
                ]
            ),
            "{found:?}"
        );
    }
    let report = status(&cfg).await;
    assert!(!report.matched, "{}", report.text);

    let copy = StoreCommand::Adopt(StoreArgs {
        store: store_location(&cfg.storage.replicas[0]).unwrap(),
    });
    execute(&cfg, &copy).await.unwrap();
    let found = start_all(&cfg, First::Replica).await;
    assert_eq!(found, [StoreStatus::Verified, StoreStatus::Verified]);
}

/// The old disk kept as a replica after its footage was copied to a new
/// primary is still the recorded store: the new one waits to be adopted.
#[tokio::test]
async fn a_primary_copied_from_a_kept_disk_is_adopted() {
    let dir = tempfile::tempdir().unwrap();
    let old = installation(dir.path(), "falcon.sqlite", "old");
    assert_eq!(start(&old).await, StoreStatus::Verified);
    copy_store(&dir.path().join("old"), &dir.path().join("new"));
    let mut cfg = installation(dir.path(), "falcon.sqlite", "new");
    cfg.storage.replicas = vec![old.storage.primary.clone()];

    let found = start_all(&cfg, First::Primary).await;
    assert!(
        matches!(
            found.as_slice(),
            [
                StoreStatus::Refused(StoreMismatch::Copied(_)),
                StoreStatus::Verified
            ]
        ),
        "{found:?}"
    );
    let copy = StoreCommand::Adopt(StoreArgs {
        store: store_location(&cfg.storage.primary).unwrap(),
    });
    execute(&cfg, &copy).await.unwrap();
    let found = start_all(&cfg, First::Primary).await;
    assert_eq!(found, [StoreStatus::Verified, StoreStatus::Verified]);
}

/// A live claim is respected and a dead one taken over after two minutes:
/// the ledger must ask for claims older than that, and none younger.
#[tokio::test]
async fn a_claim_goes_stale_after_two_minutes() {
    let pool = Pool::connect_in_memory_for_tests().await.unwrap();
    let mut repos = Repositories::from_pool(pool);
    let asked = Arc::new(std::sync::Mutex::new(None));
    let seen = asked.clone();
    let mut stores = MockStoreIdentityRepo::new();
    stores
        .expect_claim()
        .return_once(move |_, _, stale_before| {
            *seen.lock().unwrap() = Some(stale_before);
            Ok(true)
        });
    repos.stores = Arc::new(stores);

    let lease = SignedDuration::from_mins(2);
    let before = Timestamp::now();
    let ledger = DbStoreLedger::new(&repos);
    assert!(ledger.claim(Uuid::now_v7(), Uuid::now_v7()).await.unwrap());
    let cutoff = asked.lock().unwrap().take().unwrap();
    assert!(
        (before - lease..=Timestamp::now() - lease).contains(&cutoff),
        "{cutoff}"
    );
}

/// With several stores a command must name one that is configured.
#[tokio::test]
async fn a_store_is_named_when_there_are_several() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = installation(dir.path(), "falcon.sqlite", "segments");
    let replica = StorageBackendConfig::Filesystem {
        root: dir.path().join("replica"),
    };
    let name = store_location(&replica).unwrap().unwrap();
    cfg.storage.replicas = vec![replica, StorageBackendConfig::Memory];
    let error = execute(&cfg, &adopt()).await.unwrap_err().to_string();
    assert!(error.contains(&name), "{error}");
    let named = |store: &str| {
        StoreCommand::Adopt(StoreArgs {
            store: Some(store.into()),
        })
    };
    assert!(execute(&cfg, &named("fs:/elsewhere")).await.is_err());
    execute(&cfg, &named(&name)).await.unwrap();
    let report = status(&cfg).await;
    assert_eq!(report.text.lines().count(), 2, "{}", report.text);
    assert!(report.text.contains(&format!("replica {name}: verified")));

    let memory = testkit::ConfigBuilder::in_memory().build();
    assert!(execute(&memory, &adopt()).await.is_err());
}
