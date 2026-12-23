#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::{Path, PathBuf};

use falcon_core::{CameraId, FalconConfig};
use falcon_db::{Chunk, ChunkState, ChunkTier, Pool, Repositories};
use falcon_storage::{StoreIdentities, StoreMismatch, StoreStatus};
use jiff::Timestamp;

use super::command::{Report, StoreArgs, StoreCommand, execute};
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
    let store = identity(primary, StoreRole::Primary, &reached, &repos)
        .unwrap()
        .unwrap();
    StoreIdentities::new(vec![store.clone()]).check_all().await;
    pool.shutdown(true).await;
    store.status()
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
    footage(dir.path(), "segments", &format!("{prefix}/init.m4s"));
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
