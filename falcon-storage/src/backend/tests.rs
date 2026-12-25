use bytes::Bytes;

use super::*;

async fn round_trip(storage: &dyn Storage) {
    let key = StorageKey::new("dir/a.bin").unwrap();
    storage
        .put(
            &key,
            Bytes::from_static(b"hello"),
            ContentType::octet_stream(),
        )
        .await
        .unwrap();
    let got = storage.get(&key).await.unwrap();
    assert_eq!(&got[..], b"hello");
    assert_eq!(&storage.get_range(&key, 1, 3).await.unwrap()[..], b"ell");
    assert_eq!(&storage.get_range(&key, 0, 5).await.unwrap()[..], b"hello");
    assert!(storage.get_range(&key, 5, 0).await.unwrap().is_empty());
    for (offset, len) in [(3, 3), (6, 0), (9, 1)] {
        let err = storage.get_range(&key, offset, len).await.unwrap_err();
        assert!(
            matches!(err, StorageError::RangeOutOfBounds { size: 5, .. }),
            "{offset}+{len}: {err:?}"
        );
    }
    let meta = storage.head(&key).await.unwrap().unwrap();
    assert_eq!(meta.size, 5);
    let list = storage.list("dir/".to_string(), None, 10).await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].key.as_str(), "dir/a.bin");
    // Every backend must report the length through `list`, not just
    // `head`: the memory lister carries no metadata of its own.
    assert_eq!(list[0].size, 5, "listed objects report their length");
    storage.delete(&key).await.unwrap();
    assert!(storage.head(&key).await.unwrap().is_none());
    let missing = storage.get(&key).await.unwrap_err();
    assert!(matches!(missing, StorageError::NotFound { .. }));
    let missing = storage.get_range(&key, 0, 1).await.unwrap_err();
    assert!(matches!(missing, StorageError::NotFound { .. }));
}

/// `put_file` streams a file over several parts (two whole parts and a
/// short tail, and an exact multiple with no tail) and an empty file,
/// and the object reads back byte for byte with its size returned.
#[tokio::test]
async fn put_file_streams_every_part() {
    let dir = tempfile::tempdir().unwrap();
    let fs_root = dir.path().join("fs");
    let backends = [
        OpendalStorage::memory().unwrap(),
        OpendalStorage::filesystem_durable(&fs_root).unwrap(),
    ];
    for (i, len) in [2 * UPLOAD_PART + 123, UPLOAD_PART, 0]
        .into_iter()
        .enumerate()
    {
        let body: Vec<u8> = (0..len).map(|n| (n % 251) as u8).collect();
        let path = dir.path().join(format!("spooled-{i}"));
        std::fs::write(&path, &body).unwrap();
        for storage in &backends {
            let key = StorageKey::new(format!("chunks/{i}.chunk")).unwrap();
            let size = storage
                .put_file(&key, &path, ContentType::octet_stream())
                .await
                .unwrap();
            assert_eq!(size, len as u64, "{}: size of {len}", storage.name());
            assert!(
                storage.get(&key).await.unwrap() == body,
                "{}: {len} bytes round trip",
                storage.name()
            );
        }
    }
    let missing = backends[0]
        .put_file(
            &StorageKey::new("chunks/missing.chunk").unwrap(),
            &dir.path().join("absent"),
            ContentType::octet_stream(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(missing, StorageError::Backend { .. }),
        "{missing:?}"
    );
}

#[tokio::test]
async fn memory_round_trip() {
    let s = OpendalStorage::memory().unwrap();
    round_trip(&s).await;
    assert_eq!(s.name(), "memory");
}

/// opendal's `Fs` root is a `String`, so a non-UTF-8 root cannot be
/// represented faithfully — a lossy conversion would make the write path
/// and the durable variant's fsync path diverge. Both constructors must
/// reject such roots loudly at construction (storage/backends.md).
#[cfg(unix)]
#[tokio::test]
async fn non_utf8_root_is_rejected_at_construction() {
    use std::os::unix::ffi::OsStrExt as _;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp
        .path()
        .join(std::ffi::OsStr::from_bytes(b"seg\xFFments"));
    for result in [
        OpendalStorage::filesystem(&root),
        OpendalStorage::filesystem_durable(&root),
    ] {
        let err = result.unwrap_err();
        assert!(matches!(err, StorageError::Backend { .. }), "got {err:?}");
        assert!(
            err.to_string().contains("UTF-8"),
            "error should name the constraint, got: {err}"
        );
    }
}

#[tokio::test]
async fn filesystem_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let s = OpendalStorage::filesystem(tmp.path()).unwrap();
    round_trip(&s).await;
}

/// Insert keys in non-lexicographic order, then page through the listing
/// with a small `limit`. The concatenation of pages (each paged by the
/// last returned key) must be the globally sorted, gap-free walk of all
/// keys — proving drain-then-sort-then-truncate keeps cross-page ordering
/// correct even when the backend's native lister order is not sorted.
async fn paginated_walk_is_globally_sorted(storage: &dyn Storage) {
    // 9 keys under a common prefix, inserted in a deliberately jumbled
    // (non-lexicographic) order.
    let insert_order = [
        "walk/seg-00000005.m4s",
        "walk/seg-00000001.m4s",
        "walk/seg-00000008.m4s",
        "walk/seg-00000000.m4s",
        "walk/seg-00000003.m4s",
        "walk/seg-00000007.m4s",
        "walk/seg-00000002.m4s",
        "walk/seg-00000006.m4s",
        "walk/seg-00000004.m4s",
    ];
    for k in insert_order {
        let key = StorageKey::new(k).unwrap();
        storage
            .put(&key, Bytes::from_static(b"x"), ContentType::octet_stream())
            .await
            .unwrap();
    }

    let mut sorted = insert_order.to_vec();
    sorted.sort_unstable();

    // Page with limit=3 → exactly 3 pages of 3 for 9 keys.
    let limit = 3;
    let mut after: Option<String> = None;
    let mut walked: Vec<String> = Vec::new();
    let mut pages = 0;
    loop {
        let page = storage
            .list("walk/".to_string(), after.clone(), limit)
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        pages += 1;
        assert!(page.len() <= limit, "page exceeded limit: {}", page.len());
        // Each page is itself ascending.
        for w in page.windows(2) {
            assert!(w[0].key < w[1].key, "page not ascending");
        }
        after = Some(page.last().unwrap().key.as_str().to_string());
        for m in page {
            walked.push(m.key.into_string());
        }
    }

    assert_eq!(pages, 3, "expected 3 pages of 3 keys each");
    // Globally sorted and gap-free: the walk equals the fully sorted set.
    assert_eq!(walked, sorted, "paginated walk was not globally sorted");
}

#[tokio::test]
async fn memory_paginated_walk_is_globally_sorted() {
    let s = OpendalStorage::memory().unwrap();
    paginated_walk_is_globally_sorted(&s).await;
}

#[tokio::test]
async fn filesystem_paginated_walk_is_globally_sorted() {
    let tmp = tempfile::tempdir().unwrap();
    let s = OpendalStorage::filesystem(tmp.path()).unwrap();
    paginated_walk_is_globally_sorted(&s).await;
}

/// S50: the durable variant behaves identically at the API level (put /
/// get / head / list / delete round-trip, nested keys included) while
/// fsyncing behind the scenes.
#[tokio::test]
async fn durable_filesystem_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let s = OpendalStorage::filesystem_durable(tmp.path()).unwrap();
    round_trip(&s).await;
    // Deeply nested key: parent-dir sync must handle fresh directories.
    let key = StorageKey::new("cameras/cam-1/segments/recording-x/seg-00000001.m4s").unwrap();
    s.put(
        &key,
        Bytes::from_static(b"seg"),
        ContentType::octet_stream(),
    )
    .await
    .unwrap();
    assert_eq!(&s.get(&key).await.unwrap()[..], b"seg");
}

/// S50: `from_config` selects the durable fs variant only when asked, and
/// non-filesystem backends ignore the flag.
#[tokio::test]
async fn from_config_fsync_flag_selects_variant() {
    let tmp = tempfile::tempdir().unwrap();
    let fs_cfg = falcon_core::StorageBackendConfig::Filesystem {
        root: tmp.path().to_path_buf(),
    };
    let resolver = |_: &str| None;

    let durable = OpendalStorage::from_config(&fs_cfg, &resolver, true).unwrap();
    assert!(durable.fsync_root.is_some());
    let plain = OpendalStorage::from_config(&fs_cfg, &resolver, false).unwrap();
    assert!(plain.fsync_root.is_none());

    let mem =
        OpendalStorage::from_config(&falcon_core::StorageBackendConfig::Memory, &resolver, true)
            .unwrap();
    assert!(mem.fsync_root.is_none(), "memory ignores fsync_on_write");
}
