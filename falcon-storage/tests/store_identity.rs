//! Store identity (adr/0061) over the filesystem and S3 backends: which
//! stores Falcon refuses to write to or delete from, and how an operator
//! takes one over.

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use std::sync::Arc;

use bytes::Bytes;
use falcon_storage::{
    ContentType, GuardedStorage, MemoryStoreLedger, OpendalStorage, Storage, StorageError,
    StorageKey, StoreFinding, StoreIdentity, StoreMismatch, StoreRole, StoreStatus,
};
use support::s3_storage;

const HERE: &str = "test:primary";
const FOOTAGE: &str = "cameras/c/segments/recording-r/chunk-00000000.chunk";
const MARKERS: [&str; 2] = ["_falcon/store.json", "_falcon/store.copy.json"];

/// Makes empty stores of one kind.
enum Backend {
    Filesystem(tempfile::TempDir, std::cell::Cell<u32>),
    S3,
}

impl Backend {
    fn all() -> [Self; 2] {
        let dir = tempfile::tempdir().unwrap();
        [Self::Filesystem(dir, std::cell::Cell::new(0)), Self::S3]
    }

    async fn store(&self) -> Arc<dyn Storage> {
        match self {
            Self::Filesystem(dir, made) => {
                made.set(made.get() + 1);
                let root = dir.path().join(made.get().to_string());
                Arc::new(OpendalStorage::filesystem_durable(root).unwrap())
            }
            Self::S3 => Arc::new(s3_storage().await),
        }
    }
}

fn key(name: &str) -> StorageKey {
    StorageKey::new(name).unwrap()
}

async fn put(storage: &dyn Storage, name: &str) -> Result<(), StorageError> {
    let body = Bytes::from_static(b"footage");
    storage
        .put(&key(name), body, ContentType::octet_stream())
        .await
}

/// The store as one process start sees it: a fresh identity over the same
/// backend and database.
fn identity(
    location: &str,
    storage: &Arc<dyn Storage>,
    ledger: &Arc<MemoryStoreLedger>,
) -> Arc<StoreIdentity> {
    Arc::new(StoreIdentity::new(
        location.into(),
        StoreRole::Primary,
        storage.clone(),
        ledger.clone(),
    ))
}

async fn opened(storage: &Arc<dyn Storage>, ledger: &Arc<MemoryStoreLedger>) -> Arc<StoreIdentity> {
    let store = identity(HERE, storage, ledger);
    store.check().await.unwrap();
    store
}

/// The mismatch a fresh process finds, having also proved that neither
/// writes nor deletes get through while reads do.
async fn refusal(
    location: &str,
    storage: &Arc<dyn Storage>,
    ledger: &Arc<MemoryStoreLedger>,
) -> StoreMismatch {
    let store = identity(location, storage, ledger);
    let Err(StorageError::StoreRefused { cause, .. }) = store.check().await else {
        panic!("the store must be refused");
    };
    assert_eq!(store.status(), StoreStatus::Refused(cause.clone()));

    put(storage.as_ref(), "cameras/c/kept").await.unwrap();
    let guarded = GuardedStorage::new(store);
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), b"spooled").unwrap();
    let refusals = [
        put(&guarded, "cameras/c/new").await,
        guarded
            .put_file(
                &key("cameras/c/new"),
                file.path(),
                ContentType::octet_stream(),
            )
            .await
            .map(drop),
        guarded.delete(&key("cameras/c/kept")).await,
    ];
    for refused in refusals {
        assert!(
            matches!(&refused, Err(StorageError::StoreRefused { cause: c, .. }) if *c == cause),
            "{refused:?}"
        );
    }
    assert!(storage.head(&key("cameras/c/new")).await.unwrap().is_none());
    assert_eq!(
        &guarded.get(&key("cameras/c/kept")).await.unwrap()[..],
        b"footage",
        "nothing was deleted, and reads still pass"
    );
    storage.delete(&key("cameras/c/kept")).await.unwrap();
    cause
}

/// A verified store accepts writes and deletes, across restarts.
#[tokio::test]
async fn a_new_store_is_begun_and_reopened() {
    for backend in Backend::all() {
        let storage = backend.store().await;
        let ledger = Arc::new(MemoryStoreLedger::default());
        let unchecked = GuardedStorage::new(identity(HERE, &storage, &ledger));
        assert!(matches!(
            put(&unchecked, FOOTAGE).await,
            Err(StorageError::StoreUnverified { .. })
        ));
        for _ in 0..3 {
            let store = opened(&storage, &ledger).await;
            assert_eq!(store.status(), StoreStatus::Verified);
            let guarded = GuardedStorage::new(store);
            put(&guarded, FOOTAGE).await.unwrap();
            guarded.delete(&key(FOOTAGE)).await.unwrap();
        }
    }
}

/// Issue #72: a camera pointed at another installation's store neither
/// writes to it nor deletes from it, until an operator adopts the store,
/// which then no longer belongs to the first installation.
#[tokio::test]
async fn another_installations_store_is_refused_until_adopted() {
    for backend in Backend::all() {
        let storage = backend.store().await;
        let theirs = Arc::new(MemoryStoreLedger::default());
        let ours = Arc::new(MemoryStoreLedger::default());
        opened(&storage, &theirs).await;
        put(storage.as_ref(), FOOTAGE).await.unwrap();

        assert!(matches!(
            refusal(HERE, &storage, &ours).await,
            StoreMismatch::ForeignDatabase(_)
        ));
        opened(&storage, &theirs).await;

        let store = identity(HERE, &storage, &ours);
        assert!(matches!(
            store.initialise().await,
            Err(StorageError::StoreRefused {
                cause: StoreMismatch::HoldsFootage,
                ..
            })
        ));
        store.adopt().await.unwrap();
        assert_eq!(store.status(), StoreStatus::Verified);
        assert!(storage.head(&key(FOOTAGE)).await.unwrap().is_some());
        opened(&storage, &ours).await;
        assert!(matches!(
            refusal(HERE, &storage, &theirs).await,
            StoreMismatch::ForeignDatabase(_)
        ));
    }
}

/// Issue #72: a database restored from an older backup is told by the
/// opens the store has seen since, and works again once it adopts it.
#[tokio::test]
async fn a_database_restored_from_a_backup_is_refused() {
    for backend in Backend::all() {
        let storage = backend.store().await;
        let live = Arc::new(MemoryStoreLedger::default());
        let before = Arc::new(live.backup());
        opened(&storage, &live).await;
        let backup = Arc::new(live.backup());
        opened(&storage, &live).await;
        opened(&storage, &live).await;

        assert_eq!(
            refusal(HERE, &storage, &backup).await,
            StoreMismatch::DatabaseOlder {
                database: 1,
                store: 3
            }
        );
        assert!(
            matches!(
                refusal(HERE, &storage, &before).await,
                StoreMismatch::UnknownStore(_)
            ),
            "a backup from before the store existed"
        );
        identity(HERE, &storage, &backup).adopt().await.unwrap();
        opened(&storage, &backup).await;
    }
}

/// Two databases restored from one backup each open the store once more:
/// the sequences agree, the opens do not.
#[tokio::test]
async fn two_copies_of_one_database_are_told_apart() {
    for backend in Backend::all() {
        let storage = backend.store().await;
        let first = Arc::new(MemoryStoreLedger::default());
        opened(&storage, &first).await;
        let second = Arc::new(first.backup());
        // The second copy opens a copy of the store, not this one.
        let elsewhere = backend.store().await;
        copy_markers(&storage, &elsewhere).await;
        opened(&elsewhere, &second).await;
        opened(&storage, &first).await;

        assert_eq!(
            refusal(HERE, &storage, &second).await,
            StoreMismatch::Diverged(2)
        );
    }
}

async fn copy_markers(from: &Arc<dyn Storage>, to: &Arc<dyn Storage>) {
    for name in MARKERS {
        let body = from.get(&key(name)).await.unwrap();
        to.put(&key(name), body, ContentType::octet_stream())
            .await
            .unwrap();
    }
}

/// A store restored from its own backup lacks footage the database lists.
#[tokio::test]
async fn a_store_restored_from_a_backup_is_refused() {
    for backend in Backend::all() {
        let storage = backend.store().await;
        let ledger = Arc::new(MemoryStoreLedger::default());
        opened(&storage, &ledger).await;
        let backup = backend.store().await;
        copy_markers(&storage, &backup).await;
        opened(&storage, &ledger).await;

        assert_eq!(
            refusal(HERE, &backup, &ledger).await,
            StoreMismatch::StoreOlder {
                database: 2,
                store: 1
            }
        );
    }
}

/// An unmounted volume shows an empty directory where the store was. An
/// operator who replaced the disk begins the empty store anew.
#[tokio::test]
async fn an_emptied_store_is_refused_until_initialised() {
    for backend in Backend::all() {
        let ledger = Arc::new(MemoryStoreLedger::default());
        let mounted = backend.store().await;
        opened(&mounted, &ledger).await;
        let empty = backend.store().await;
        assert_eq!(refusal(HERE, &empty, &ledger).await, StoreMismatch::Missing);
        opened(&mounted, &ledger).await;

        identity(HERE, &empty, &ledger).initialise().await.unwrap();
        opened(&empty, &ledger).await;
        assert!(
            matches!(
                refusal(HERE, &mounted, &ledger).await,
                StoreMismatch::Swapped { .. }
            ),
            "the old disk no longer belongs here"
        );
    }
}

/// Two of one database's stores exchanged are refused at both ends, and a
/// store whose configured location changed is followed.
#[tokio::test]
async fn swapped_stores_are_refused_and_moved_ones_followed() {
    for backend in Backend::all() {
        let ledger = Arc::new(MemoryStoreLedger::default());
        let (a, b) = (backend.store().await, backend.store().await);
        opened(&a, &ledger).await;
        identity("test:b", &b, &ledger).check().await.unwrap();
        for (location, storage) in [(HERE, &b), ("test:b", &a)] {
            assert!(matches!(
                refusal(location, storage, &ledger).await,
                StoreMismatch::Swapped { .. }
            ));
        }

        identity("test:moved", &a, &ledger).check().await.unwrap();
        identity("test:moved", &a, &ledger).check().await.unwrap();
    }
}

/// A store from before markers existed carries on when the database knows
/// some of its footage, and is refused when it knows none.
#[tokio::test]
async fn an_unmarked_store_is_taken_only_with_footage_the_database_knows() {
    for backend in Backend::all() {
        let storage = backend.store().await;
        put(storage.as_ref(), FOOTAGE).await.unwrap();
        put(storage.as_ref(), "cameras/c/orphan.chunk")
            .await
            .unwrap();
        let ledger = Arc::new(MemoryStoreLedger::default());
        assert_eq!(
            refusal(HERE, &storage, &ledger).await,
            StoreMismatch::UnknownFootage
        );
        ledger.index(key(FOOTAGE));
        let store = identity(HERE, &storage, &ledger);
        assert_eq!(store.inspect().await.unwrap(), StoreFinding::New);
        assert!(
            storage.head(&key(MARKERS[0])).await.unwrap().is_none(),
            "inspecting changes nothing"
        );
        store.check().await.unwrap();
        assert!(matches!(
            store.inspect().await.unwrap(),
            StoreFinding::Verified(record) if record.last_open.unwrap().sequence == 1
        ));
    }
}

/// A marker neither of whose copies reads is refused, not begun over.
#[tokio::test]
async fn an_unreadable_marker_is_refused() {
    for backend in Backend::all() {
        let storage = backend.store().await;
        let ledger = Arc::new(MemoryStoreLedger::default());
        opened(&storage, &ledger).await;
        put(storage.as_ref(), MARKERS[0]).await.unwrap();
        opened(&storage, &ledger).await;
        for name in MARKERS {
            put(storage.as_ref(), name).await.unwrap();
        }
        assert!(matches!(
            refusal(HERE, &storage, &ledger).await,
            StoreMismatch::Unreadable(_)
        ));
    }
}
