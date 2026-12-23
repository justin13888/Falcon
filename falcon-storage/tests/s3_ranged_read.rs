//! The S3 backend's ranged read against an in-process S3 endpoint that
//! answers ranges the way S3 does (RFC 9110 §14): a range inside the object
//! is `206` with exactly its bytes, a range that overhangs the end is `206`
//! with the bytes that exist (a short read), and a range starting at or past
//! the end is `416`. Both of the last two must surface as
//! [`StorageError::RangeOutOfBounds`] carrying the object's size, never as
//! short data a chunk reader would hand on as a fragment.

#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use bytes::Bytes;
use falcon_storage::{ContentType, Storage, StorageError, StorageKey};
use support::s3_storage;

/// A range inside the object reads exactly its bytes over S3.
#[tokio::test]
async fn an_inner_range_reads_exactly_its_bytes() {
    let s3 = s3_storage().await;
    let key = StorageKey::new("cameras/c/chunk-0.chunk").unwrap();
    s3.put(
        &key,
        Bytes::from_static(b"hello"),
        ContentType::octet_stream(),
    )
    .await
    .unwrap();
    assert_eq!(&s3.get_range(&key, 1, 3).await.unwrap()[..], b"ell");
    assert_eq!(&s3.get_range(&key, 0, 5).await.unwrap()[..], b"hello");
    assert_eq!(&s3.get_range(&key, 4, 1).await.unwrap()[..], b"o");
}

/// A range that overhangs the end, which S3 answers with the bytes that
/// exist, and one starting past the end, which S3 refuses with `416`, are
/// both `RangeOutOfBounds` with the object's size.
#[tokio::test]
async fn an_overhanging_range_is_out_of_bounds() {
    let s3 = s3_storage().await;
    let key = StorageKey::new("cameras/c/chunk-1.chunk").unwrap();
    s3.put(
        &key,
        Bytes::from_static(b"hello"),
        ContentType::octet_stream(),
    )
    .await
    .unwrap();
    for (offset, len) in [(3, 3), (0, 6), (5, 1), (9, 1)] {
        let err = s3.get_range(&key, offset, len).await.unwrap_err();
        assert!(
            matches!(err, StorageError::RangeOutOfBounds { size: 5, .. }),
            "{offset}+{len}: {err:?}"
        );
    }
}

/// A sealed chunk uploaded from its spool file in one part reads back by
/// range. Multipart uploads (a file over one 8 MiB part) are not served by
/// this endpoint.
#[tokio::test]
async fn a_chunk_uploaded_from_a_file_reads_back_by_range() {
    let s3 = s3_storage().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spooled.chunk");
    std::fs::write(&path, b"fragment-afragment-b").unwrap();
    let key = StorageKey::new("cameras/c/chunk-2.chunk").unwrap();
    let size = s3
        .put_file(&key, &path, ContentType::octet_stream())
        .await
        .unwrap();
    assert_eq!(size, 20);
    assert_eq!(
        &s3.get_range(&key, 10, 10).await.unwrap()[..],
        b"fragment-b"
    );
}

/// A ranged read of a missing object is `NotFound`.
#[tokio::test]
async fn a_missing_object_is_not_found() {
    let s3 = s3_storage().await;
    let key = StorageKey::new("cameras/c/absent.chunk").unwrap();
    let err = s3.get_range(&key, 0, 1).await.unwrap_err();
    assert!(matches!(err, StorageError::NotFound { .. }), "{err:?}");
}
