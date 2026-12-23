#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;

use super::store::REOPEN_AFTER;
use super::*;
use crate::OpendalStorage;
use crate::error::BackendError;
use crate::storage::{ContentType, ObjectMetadata, Storage, StorageKey};

/// A backend that can be taken down, or whose puts tear after a number of
/// them: half the object is written and the put fails, as on a full disk or
/// in a crash.
struct Faulty {
    inner: OpendalStorage,
    whole_puts: AtomicUsize,
    down: AtomicBool,
    listings: AtomicUsize,
    /// A process that opens the store right after the next read of it.
    rival: parking_lot::Mutex<Option<Arc<StoreIdentity>>>,
}

impl Faulty {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: OpendalStorage::memory().unwrap(),
            whole_puts: AtomicUsize::new(usize::MAX),
            down: AtomicBool::new(false),
            listings: AtomicUsize::new(0),
            rival: parking_lot::Mutex::default(),
        })
    }

    fn fault() -> StorageError {
        StorageError::Backend {
            backend: "faulty".into(),
            source: BackendError::Io(std::io::Error::from_raw_os_error(28)),
        }
    }

    async fn answer(&self) -> Result<(), StorageError> {
        tokio::task::yield_now().await;
        if self.down.load(Ordering::SeqCst) {
            return Err(Self::fault());
        }
        Ok(())
    }
}

#[async_trait]
impl Storage for Faulty {
    fn name(&self) -> &str {
        "faulty"
    }
    async fn put(
        &self,
        key: &StorageKey,
        body: Bytes,
        content_type: ContentType,
    ) -> Result<(), StorageError> {
        self.answer().await?;
        let left = self.whole_puts.load(Ordering::SeqCst);
        if left == 0 {
            let torn = body.slice(..body.len() / 2);
            self.inner.put(key, torn, content_type).await?;
            return Err(Self::fault());
        }
        self.whole_puts.store(left - 1, Ordering::SeqCst);
        self.inner.put(key, body, content_type).await
    }
    async fn get(&self, key: &StorageKey) -> Result<Bytes, StorageError> {
        self.answer().await?;
        let read = self.inner.get(key).await;
        let rival = self.rival.lock().take();
        if let Some(rival) = rival {
            rival.check().await?;
        }
        read
    }
    async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.answer().await?;
        self.inner.delete(key).await
    }
    async fn head(&self, key: &StorageKey) -> Result<Option<ObjectMetadata>, StorageError> {
        self.answer().await?;
        self.inner.head(key).await
    }
    async fn list(
        &self,
        prefix: String,
        after: Option<String>,
        limit: usize,
    ) -> Result<Vec<ObjectMetadata>, StorageError> {
        self.answer().await?;
        self.listings.fetch_add(1, Ordering::SeqCst);
        self.inner.list(prefix, after, limit).await
    }
}

fn store(
    role: StoreRole,
    storage: &Arc<Faulty>,
    ledger: &Arc<dyn StoreLedger>,
) -> Arc<StoreIdentity> {
    Arc::new(StoreIdentity::new(
        "test".into(),
        role,
        storage.clone(),
        ledger.clone(),
    ))
}

fn ledger() -> Arc<dyn StoreLedger> {
    Arc::new(MemoryStoreLedger::default())
}

/// The sequence of the store's last open in the ledger.
async fn sequence(ledger: &Arc<dyn StoreLedger>) -> u64 {
    let record = ledger.at("test").await.unwrap().unwrap();
    record.last_open.map_or(0, |open| open.sequence)
}

/// A crash at any write of an open, with that write torn, leaves a store
/// the next start still verifies: a first open and a later one.
#[tokio::test]
async fn a_crash_at_any_marker_write_is_survived() {
    for opens_before in 0..2 {
        for whole_puts in 0..4 {
            let (storage, ledger) = (Faulty::new(), ledger());
            for _ in 0..opens_before {
                let earlier = store(StoreRole::Primary, &storage, &ledger);
                earlier.check().await.unwrap();
            }
            storage.whole_puts.store(whole_puts, Ordering::SeqCst);
            let _ = store(StoreRole::Primary, &storage, &ledger).check().await;

            storage.whole_puts.store(usize::MAX, Ordering::SeqCst);
            let next = store(StoreRole::Primary, &storage, &ledger);
            next.check()
                .await
                .unwrap_or_else(|e| panic!("{opens_before} opens, {whole_puts} puts: {e}"));
        }
    }
}

/// On a full disk every marker write tears, at every start. The store stays
/// verified, so eviction can still free space.
#[tokio::test]
async fn a_full_disk_keeps_a_known_store_verified() {
    let (storage, ledger) = (Faulty::new(), ledger());
    let established = store(StoreRole::Primary, &storage, &ledger);
    established.check().await.unwrap();
    storage.whole_puts.store(0, Ordering::SeqCst);
    for _ in 0..4 {
        let restarted = store(StoreRole::Primary, &storage, &ledger);
        restarted.check().await.unwrap();
        restarted.check().await.unwrap();
        let guarded = GuardedStorage::new(restarted);
        let key = StorageKey::new("cameras/c/old.chunk").unwrap();
        guarded.delete(&key).await.unwrap();
    }
    assert_eq!(sequence(&ledger).await, 1, "no open completed");
    storage.whole_puts.store(usize::MAX, Ordering::SeqCst);
    established.check().await.unwrap();
    let recovered = store(StoreRole::Primary, &storage, &ledger);
    recovered.check().await.unwrap();
    assert_eq!(sequence(&ledger).await, 2);
}

/// A store that stops answering keeps its verdict for writes, which fail or
/// succeed by themselves, but nothing is deleted on an unconfirmed store.
/// One that never answered was never verified.
#[tokio::test]
async fn an_outage_is_not_a_mismatch() {
    let (storage, ledger) = (Faulty::new(), ledger());
    let running = store(StoreRole::Primary, &storage, &ledger);
    running.check().await.unwrap();
    storage.down.store(true, Ordering::SeqCst);
    let stores = StoreIdentities::new(vec![running.clone()]);
    assert!(stores.verify_for_deletes().await.is_err());
    assert_eq!(running.status(), StoreStatus::Verified);

    let booted = store(StoreRole::Primary, &storage, &ledger);
    booted.check().await.unwrap_err();
    assert!(matches!(booted.status(), StoreStatus::Unreachable(_)));
    assert!(booted.permit().is_err());
    storage.down.store(false, Ordering::SeqCst);
    booted.check().await.unwrap();
    booted.permit().unwrap();
}

/// A marker that vanishes under a running process, as an unmount does,
/// refuses it at the next check, and its return lifts the refusal.
#[tokio::test]
async fn an_unmount_is_noticed_and_a_remount_lifts_it() {
    let (storage, ledger) = (Faulty::new(), ledger());
    let running = store(StoreRole::Primary, &storage, &ledger);
    running.check().await.unwrap();
    let mut kept = Vec::new();
    for slot in [marker::Slot::Main, marker::Slot::Copy] {
        let key = slot.key().unwrap();
        kept.push((key.clone(), storage.get(&key).await.unwrap()));
        storage.delete(&key).await.unwrap();
    }
    running.check().await.unwrap_err();
    assert_eq!(
        running.status(),
        StoreStatus::Refused(StoreMismatch::Missing)
    );
    for (key, body) in kept {
        storage
            .put(&key, body, ContentType::octet_stream())
            .await
            .unwrap();
    }
    running.check().await.unwrap();
    assert_eq!(running.status(), StoreStatus::Verified);
}

/// A long-running process opens its store again every hour, so a backup
/// taken while it ran is told apart without a restart in between.
#[tokio::test(start_paused = true)]
async fn a_backup_taken_during_a_long_run_is_told_apart() {
    let storage = Faulty::new();
    let live = Arc::new(MemoryStoreLedger::default());
    let ledger: Arc<dyn StoreLedger> = live.clone();
    let running = store(StoreRole::Primary, &storage, &ledger);
    running.check().await.unwrap();
    let backup: Arc<dyn StoreLedger> = Arc::new(live.backup());

    tokio::time::advance(Duration::from_secs(59 * 60)).await;
    running.check().await.unwrap();
    assert_eq!(sequence(&ledger).await, 1);
    tokio::time::advance(Duration::from_secs(60)).await;
    running.check().await.unwrap();
    assert_eq!(sequence(&ledger).await, 2);

    let restored = store(StoreRole::Primary, &storage, &backup);
    assert!(matches!(
        restored.check().await,
        Err(StorageError::StoreRefused {
            cause: StoreMismatch::DatabaseOlder {
                database: 1,
                store: 2
            },
            ..
        })
    ));
}

/// Replicas sharing one database and store (adr/0007) start and check at
/// once, on a store none has opened and again as its opens come due. Every
/// store operation yields, so their steps interleave; none ever finds a
/// mismatch, and each ends verified.
#[tokio::test(start_paused = true)]
async fn processes_sharing_a_store_never_refuse_it() {
    let (storage, ledger) = (Faulty::new(), ledger());
    let replicas: Vec<_> = (0..5)
        .map(|_| store(StoreRole::Primary, &storage, &ledger))
        .collect();
    for round in 0..8 {
        let checks = replicas.iter().enumerate().map(|(i, replica)| async move {
            for _ in 0..i * round {
                tokio::task::yield_now().await;
            }
            replica.check().await
        });
        for outcome in join_all(checks).await {
            outcome.unwrap();
        }
        tokio::time::advance(REOPEN_AFTER).await;
    }
    for replica in &replicas {
        assert_eq!(replica.status(), StoreStatus::Verified);
    }
    let restarted = store(StoreRole::Primary, &storage, &ledger);
    restarted.check().await.unwrap();
    assert!(sequence(&ledger).await > 8);
}

/// Another process opening the store between this one's read of the marker
/// and of the database is not a mismatch, on a new store or a known one.
#[tokio::test(start_paused = true)]
async fn an_open_completing_during_a_check_is_not_a_mismatch() {
    let (storage, ledger) = (Faulty::new(), ledger());
    for opens_before in [0, 2] {
        assert_eq!(ledger.at("test").await.unwrap().is_some(), opens_before > 0);
        let rival = store(StoreRole::Primary, &storage, &ledger);
        *storage.rival.lock() = Some(rival.clone());
        let checking = store(StoreRole::Primary, &storage, &ledger);
        checking.check().await.unwrap();
        assert_eq!(rival.status(), StoreStatus::Verified);
        assert_eq!(sequence(&ledger).await, opens_before + 2);
    }
}

/// Listing a large store can outlast the claim an open holds, so footage is
/// listed once, before the claim, and never again under it.
#[tokio::test]
async fn an_unmarked_store_is_listed_once() {
    let storage = Faulty::new();
    let live = Arc::new(MemoryStoreLedger::default());
    let key = StorageKey::new("cameras/c/old.chunk").unwrap();
    let body = Bytes::from_static(b"footage");
    storage
        .put(&key, body, ContentType::octet_stream())
        .await
        .unwrap();
    live.index(key);
    let ledger: Arc<dyn StoreLedger> = live;
    let starting = store(StoreRole::Primary, &storage, &ledger);
    starting.check().await.unwrap();
    starting.check().await.unwrap();
    assert_eq!(storage.listings.load(Ordering::SeqCst), 1);
}

/// A process that died holding the claim holds up a store never opened,
/// but not one the database already knows.
#[tokio::test(start_paused = true)]
async fn an_abandoned_claim_holds_up_only_a_first_open() {
    let (storage, ledger) = (Faulty::new(), ledger());
    let dead = Uuid::now_v7();
    let id = ledger
        .insert_or_get("test", Uuid::now_v7())
        .await
        .unwrap()
        .id;
    assert!(ledger.claim(id, dead).await.unwrap());
    let starting = store(StoreRole::Primary, &storage, &ledger);
    starting.check().await.unwrap_err();
    assert!(matches!(starting.status(), StoreStatus::Unreachable(_)));
    starting.adopt().await.unwrap_err();

    ledger.release(id, dead).await.unwrap();
    starting.check().await.unwrap();
    assert!(ledger.claim(id, dead).await.unwrap());
    let restarted = store(StoreRole::Primary, &storage, &ledger);
    restarted.check().await.unwrap();
    assert_eq!(sequence(&ledger).await, 1);
}

/// A store copied to two new locations is followed at the primary, not at
/// the replica, and the store at its old location stays unconfigured.
#[tokio::test]
async fn of_two_copies_the_primary_is_followed() {
    let (old, ledger) = (Faulty::new(), ledger());
    let recorded = store(StoreRole::Primary, &old, &ledger);
    recorded.check().await.unwrap();
    let mut copies = Vec::new();
    for (location, role) in [
        ("replica", StoreRole::Replica),
        ("primary", StoreRole::Primary),
    ] {
        let copy = Faulty::new();
        for slot in [marker::Slot::Main, marker::Slot::Copy] {
            let key = slot.key().unwrap();
            let body = old.get(&key).await.unwrap();
            copy.put(&key, body, ContentType::octet_stream())
                .await
                .unwrap();
        }
        copies.push(Arc::new(
            StoreIdentity::new(location.into(), role, copy, ledger.clone())
                .with_configured(vec!["primary".into(), "replica".into()]),
        ));
    }
    StoreIdentities::new(copies.clone()).check_all().await;
    let statuses: Vec<_> = copies.iter().map(|copy| copy.status()).collect();
    assert_eq!(
        statuses,
        [
            StoreStatus::Refused(StoreMismatch::Copied("primary".into())),
            StoreStatus::Verified
        ]
    );
}

/// Deletes depend on the primary alone; recovery on every store footage is
/// read from; neither on a replica.
#[tokio::test]
async fn each_operation_depends_on_the_stores_it_reads() {
    for (role, deletes, recovery) in [
        (StoreRole::Primary, false, false),
        (StoreRole::Fallback, true, false),
        (StoreRole::Replica, true, true),
    ] {
        let storage = Faulty::new();
        store(role, &storage, &ledger()).check().await.unwrap();
        let foreign = StoreIdentities::new(vec![store(role, &storage, &ledger())]);
        assert_eq!(foreign.verify_for_deletes().await.is_ok(), deletes);
        assert_eq!(foreign.verify_for_recovery().await.is_ok(), recovery);
        foreign.check_all().await;
        let status = foreign.iter().next().unwrap().status();
        assert!(matches!(status, StoreStatus::Refused(_)), "{role:?}");
    }
    StoreIdentities::default()
        .verify_for_recovery()
        .await
        .unwrap();
}

#[test]
fn a_location_names_the_place_and_no_credential() {
    let filesystem = |root: &str| {
        store_location(&StorageBackendConfig::Filesystem { root: root.into() })
            .unwrap()
            .unwrap()
    };
    assert_eq!(filesystem("/data/segments/"), "fs:/data/segments");
    assert!(filesystem("data").starts_with("fs:/"));
    assert_eq!(store_location(&StorageBackendConfig::Memory).unwrap(), None);
    let s3 = |prefix: &str, endpoint: Option<&str>| {
        store_location(&StorageBackendConfig::S3 {
            bucket: "footage".into(),
            region: "eu-west-1".into(),
            prefix: prefix.into(),
            endpoint: endpoint.map(|url| url.parse().unwrap()),
            access_key_id: Some("AKIA".into()),
            secret_key_env: None,
        })
        .unwrap()
        .unwrap()
    };
    assert_eq!(s3("/site-a/", None), "s3:eu-west-1/footage/site-a");
    assert_eq!(s3("", None), "s3:eu-west-1/footage");
    assert_eq!(
        s3("a", Some("http://user:secret@minio:9000/")),
        "s3:minio:9000/footage/a"
    );
}
