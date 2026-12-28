#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use proptest::prelude::*;

use super::*;
use crate::encryption::{Envelope, MemoryDekStore};
use crate::error::EncryptionError;
use crate::key_vault::{KeyVault, SecretKey};
use crate::{ENVELOPE_OVERHEAD, OpendalStorage};

struct StaticVault;

#[async_trait]
impl KeyVault for StaticVault {
    async fn current_key(&self) -> Result<SecretKey, EncryptionError> {
        SecretKey::from_slice(&[7u8; 32])
    }
}

const KEY: &str = "cameras/c/segments/recording-r/chunk-00000000.chunk";

fn key() -> StorageKey {
    StorageKey::new(KEY).unwrap()
}

/// The camera every test chunk belongs to.
fn camera() -> CameraId {
    static CAMERA: std::sync::LazyLock<CameraId> = std::sync::LazyLock::new(CameraId::new);
    *CAMERA
}

/// A store over a fresh memory backend, spooling in `spool_dir`.
fn store(spool_dir: &std::path::Path, encrypted: bool) -> (ChunkStore, Arc<dyn Storage>) {
    let backend: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
    let mut store = ChunkStore::new(backend.clone(), Spool::dir(spool_dir));
    if encrypted {
        store = store.with_encryption(Arc::new(Envelope::new(
            Arc::new(StaticVault),
            Arc::new(MemoryDekStore::default()),
        )));
    }
    (store, backend)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Append every fragment to a fresh chunk and return their ranges.
async fn write_chunk(store: &ChunkStore, fragments: &[Vec<u8>]) -> Vec<FragmentRange> {
    store.begin(&key()).await.unwrap();
    let mut index = Vec::new();
    for fragment in fragments {
        index.push(
            store
                .append(&key(), camera(), Bytes::from(fragment.clone()))
                .await
                .unwrap(),
        );
    }
    index
}

fn fragments() -> impl Strategy<Value = Vec<Vec<u8>>> {
    prop::collection::vec(prop::collection::vec(any::<u8>(), 1..256), 1..16)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Every fragment reads back as written: from the spool while the chunk
    /// is open, and from the backend once it is sealed.
    #[test]
    fn fragments_round_trip_before_and_after_seal(
        fragments in fragments(),
        encrypted in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (store, backend) = store(dir.path(), encrypted);
        runtime().block_on(async {
            let index = write_chunk(&store, &fragments).await;
            for (range, fragment) in index.iter().zip(&fragments) {
                let read = store.read_fragment(&key(), camera(),*range).await.unwrap();
                prop_assert_eq!(&read[..], &fragment[..]);
            }
            let size = store.seal(&key()).await.unwrap();
            prop_assert_eq!(store.spooled().await.unwrap(), Vec::<StorageKey>::new());
            prop_assert_eq!(backend.head(&key()).await.unwrap().unwrap().size, size);
            for (range, fragment) in index.iter().zip(&fragments) {
                let read = store.read_fragment(&key(), camera(),*range).await.unwrap();
                prop_assert_eq!(&read[..], &fragment[..]);
            }
            Ok(())
        })?;
    }

    /// The index and the bytes agree: ranges tile the chunk from byte 0 with
    /// no gap or overlap, their total is the sealed object's size, and each
    /// range of the raw object is that fragment's stored form (the fragment
    /// itself in plaintext, a sealed payload `ENVELOPE_OVERHEAD` bytes
    /// longer when encrypted).
    #[test]
    fn index_tiles_the_chunk_bytes(
        fragments in fragments(),
        encrypted in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (store, backend) = store(dir.path(), encrypted);
        runtime().block_on(async {
            let index = write_chunk(&store, &fragments).await;
            let size = store.seal(&key()).await.unwrap();
            let raw = backend.get(&key()).await.unwrap();
            prop_assert_eq!(raw.len() as u64, size);
            let mut expected_offset = 0;
            for (range, fragment) in index.iter().zip(&fragments) {
                prop_assert_eq!(range.offset, expected_offset);
                let overhead = if encrypted { ENVELOPE_OVERHEAD as u64 } else { 0 };
                prop_assert_eq!(range.len, fragment.len() as u64 + overhead);
                let stored = &raw[range.offset as usize..range.end() as usize];
                if encrypted {
                    prop_assert_ne!(stored, &fragment[..]);
                } else {
                    prop_assert_eq!(stored, &fragment[..]);
                }
                expected_offset = range.end();
            }
            prop_assert_eq!(expected_offset, size);
            Ok(())
        })?;
    }

    /// A crash that cuts the spool entry anywhere keeps exactly the
    /// fragments that lie wholly before the cut, each readable as written,
    /// and cuts the entry to the end of the last of them.
    #[test]
    fn crash_truncation_keeps_exactly_the_whole_fragments(
        fragments in fragments(),
        encrypted in any::<bool>(),
        cut in any::<prop::sample::Index>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (store, _backend) = store(dir.path(), encrypted);
        runtime().block_on(async {
            let index = write_chunk(&store, &fragments).await;
            let total = index.last().unwrap().end();
            let cut = cut.index(usize::try_from(total).unwrap() + 1) as u64;
            std::fs::OpenOptions::new()
                .write(true)
                .open(dir.path().join(SPOOL_SUBDIR).join(KEY))
                .unwrap()
                .set_len(cut)
                .unwrap();

            let recovered = store.recover(&key(), camera(),&index).await.unwrap();
            let whole = index.iter().filter(|r| r.end() <= cut).count();
            prop_assert_eq!(recovered.source, RecoverySource::Spool);
            prop_assert_eq!(recovered.kept, whole);
            let kept_end = whole.checked_sub(1).map_or(0, |i| index[i].end());
            prop_assert_eq!(recovered.size, kept_end);
            prop_assert_eq!(
                std::fs::metadata(dir.path().join(SPOOL_SUBDIR).join(KEY)).unwrap().len(),
                kept_end
            );
            for (range, fragment) in index.iter().zip(&fragments).take(whole) {
                let read = store.read_fragment(&key(), camera(),*range).await.unwrap();
                prop_assert_eq!(&read[..], &fragment[..]);
            }
            // The cut fragments are gone from the bytes, not just the index.
            if let Some(cut_range) = index.get(whole) {
                prop_assert!(store.read_fragment(&key(), camera(),*cut_range).await.is_err());
            }
            Ok(())
        })?;
    }

    /// A chunk's index reads back from the sealed object, whatever its
    /// length, and changes nothing about reading its fragments. The object
    /// is the fragments, then one `free` box players skip.
    #[test]
    fn a_sealed_chunk_ends_with_its_index(
        fragments in fragments(),
        index in prop_oneof![
            prop::collection::vec(any::<u8>(), 0..300),
            // Either side of what is read at first.
            prop::collection::vec(any::<u8>(), 16_200..16_500),
        ],
        encrypted in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (store, backend) = store(dir.path(), encrypted);
        runtime().block_on(async {
            let ranges = write_chunk(&store, &fragments).await;
            store.append_index(&key(), camera(), Bytes::from(index.clone())).await.unwrap();
            let size = store.seal(&key()).await.unwrap();
            let read = store.read_index(&key(), camera(), size).await.unwrap().unwrap();
            prop_assert_eq!(&read[..], &index[..]);
            for (range, fragment) in ranges.iter().zip(&fragments) {
                let read = store.read_fragment(&key(), camera(), *range).await.unwrap();
                prop_assert_eq!(&read[..], &fragment[..]);
            }
            let end = ranges.last().unwrap().end();
            let raw = backend.get(&key()).await.unwrap();
            let tail = &raw[end as usize..];
            prop_assert_eq!(&tail[..4], &u32::try_from(size - end).unwrap().to_be_bytes()[..]);
            prop_assert_eq!(&tail[4..8], b"free");
            Ok(())
        })?;
    }

    /// Of an encrypted chunk's index, no changed byte goes unnoticed: it
    /// does not open, or is no index at all.
    #[test]
    fn an_altered_index_is_never_returned(
        at in any::<prop::sample::Index>(),
        flip in 1_u8..,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (store, backend) = store(dir.path(), true);
        runtime().block_on(async {
            let end = write_chunk(&store, &[vec![1; 9]]).await[0].end();
            store.append_index(&key(), camera(), Bytes::from_static(b"index")).await.unwrap();
            let size = store.seal(&key()).await.unwrap();
            let mut raw = backend.get(&key()).await.unwrap().to_vec();
            prop_assert!(!raw.windows(5).any(|w| w == b"index"), "it is sealed");
            let at = end as usize + at.index((size - end) as usize);
            raw[at] ^= flip;
            backend.put(&key(), Bytes::from(raw), ContentType::octet_stream()).await.unwrap();
            let read = store.read_index(&key(), camera(), size).await;
            prop_assert!(!matches!(read, Ok(Some(_))), "{:?}", read);
            Ok(())
        })?;
    }

    /// The pure rule: the surviving prefix is the leading run of fragments
    /// that end at or before `len` without overlapping their predecessor.
    #[test]
    fn surviving_prefix_is_the_leading_whole_run(
        lens in prop::collection::vec(1u64..100, 0..20),
        len in 0u64..2_000,
    ) {
        let mut offset = 0;
        let index: Vec<FragmentRange> = lens
            .iter()
            .map(|&l| {
                let r = FragmentRange { offset, len: l };
                offset += l;
                r
            })
            .collect();
        let kept = surviving_prefix(&index, len);
        prop_assert!(index[..kept].iter().all(|r| r.end() <= len));
        prop_assert!(index.get(kept).is_none_or(|r| r.end() > len));
    }

    /// Each fragment of a sealed, encrypted chunk decrypts from a ranged
    /// read of its own bytes alone, and the same bytes written into
    /// another chunk, or at another offset, do not open for the same
    /// camera: the associated data refuses them.
    #[test]
    fn a_sealed_fragment_opens_from_its_range_and_nowhere_else(
        fragments in fragments(),
        pick in any::<prop::sample::Index>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (store, backend) = store(dir.path(), true);
        runtime().block_on(async {
            let index = write_chunk(&store, &fragments).await;
            store.seal(&key()).await.unwrap();
            let i = pick.index(index.len());
            let range = index[i];
            let stored = backend.get_range(&key(), range.offset, range.len).await.unwrap();
            prop_assert_eq!(&store.read_fragment(&key(), camera(),range).await.unwrap()[..], &fragments[i][..]);

            // The same bytes as the first fragment of another chunk, and
            // of this chunk's own key at another offset.
            let other = StorageKey::new("cameras/d/segments/recording-r/chunk-00000000.chunk").unwrap();
            store.begin(&other).await.unwrap();
            let decoy = store
                .append(&other, CameraId::new(), Bytes::from(vec![0u8; 1]))
                .await
                .unwrap();
            let mut planted = backend.get(&key()).await.unwrap().to_vec();
            planted.splice(0..0, std::iter::repeat_n(0u8, 3));
            backend.put(&key(), Bytes::from(planted), ContentType::octet_stream()).await.unwrap();
            let moved = FragmentRange { offset: range.offset + 3, len: range.len };
            prop_assert!(store.read_fragment(&key(), camera(),moved).await.is_err());
            store.discard_spooled(&other).await.unwrap();
            backend.put(&other, stored.clone(), ContentType::octet_stream()).await.unwrap();
            let there = FragmentRange { offset: decoy.offset, len: range.len };
            prop_assert!(store.read_fragment(&other, camera(), there).await.is_err());
            Ok(())
        })?;
    }

    /// A fragment read for another camera, at its own chunk key and byte
    /// range, is refused on its data key's scope alone, whether its chunk
    /// is open or sealed.
    #[test]
    fn a_fragment_read_for_another_camera_is_refused_on_its_scope(
        fragments in fragments(),
        pick in any::<prop::sample::Index>(),
        sealed in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (store, _backend) = store(dir.path(), true);
        runtime().block_on(async {
            let index = write_chunk(&store, &fragments).await;
            if sealed {
                store.seal(&key()).await.unwrap();
            }
            let range = index[pick.index(index.len())];
            let refused = store.read_fragment(&key(), CameraId::new(), range).await;
            prop_assert!(
                matches!(
                    refused,
                    Err(StorageError::Encryption(EncryptionError::WrongScope { .. }))
                ),
                "{:?}",
                refused
            );
            prop_assert!(store.read_fragment(&key(), camera(), range).await.is_ok());
            Ok(())
        })?;
    }
}

#[test]
fn surviving_prefix_stops_at_an_overlap() {
    let index = [
        FragmentRange { offset: 0, len: 10 },
        FragmentRange { offset: 5, len: 10 },
        FragmentRange { offset: 15, len: 1 },
    ];
    assert_eq!(surviving_prefix(&index, 100), 1);
}

/// A hole the filesystem reads back as zeros is the right length but not
/// the bytes written. With encryption on, it fails to open and ends the
/// surviving prefix; recovery cuts it and everything after.
#[tokio::test]
async fn recovery_cuts_an_encrypted_fragment_that_does_not_open() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _backend) = store(dir.path(), true);
    let fragments = vec![vec![1u8; 32], vec![2u8; 32], vec![3u8; 32]];
    let index = write_chunk(&store, &fragments).await;
    let path = dir.path().join(SPOOL_SUBDIR).join(KEY);
    let mut bytes = std::fs::read(&path).unwrap();
    for b in &mut bytes[index[1].offset as usize..index[1].end() as usize] {
        *b = 0;
    }
    std::fs::write(&path, &bytes).unwrap();

    let recovered = store.recover(&key(), camera(), &index).await.unwrap();
    assert_eq!(recovered.kept, 1);
    assert_eq!(recovered.size, index[0].end());
    assert_eq!(std::fs::metadata(&path).unwrap().len(), index[0].end());
}

/// A chunk uploaded before the crash, but never marked sealed, is
/// recovered from the object; one never uploaded and never spooled is
/// missing.
#[tokio::test]
async fn recovery_falls_back_to_the_object_then_to_missing() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _backend) = store(dir.path(), false);
    let index = write_chunk(&store, &[vec![1u8; 8], vec![2u8; 8]]).await;
    store.seal(&key()).await.unwrap();
    let recovered = store.recover(&key(), camera(), &index).await.unwrap();
    assert_eq!(
        recovered,
        Recovered {
            kept: 2,
            size: 16,
            source: RecoverySource::Stored
        }
    );

    store.delete(&key()).await.unwrap();
    let recovered = store.recover(&key(), camera(), &index).await.unwrap();
    assert_eq!(recovered.source, RecoverySource::Missing);
    assert_eq!(recovered.kept, 0);
}

/// A crash after the index was appended, or an upload that failed, leaves it
/// in the spool: recovery cuts it off with whatever else is past the last
/// fragment, so the retried seal appends it again in the same place.
#[tokio::test]
async fn recovery_cuts_the_index_off_an_unsealed_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _backend) = store(dir.path(), true);
    let ranges = write_chunk(&store, &[vec![1u8; 8], vec![2u8; 8]]).await;
    for index in [b"first".as_slice(), b"again"] {
        store
            .append_index(&key(), camera(), Bytes::from_static(index))
            .await
            .unwrap();
        let recovered = store.recover(&key(), camera(), &ranges).await.unwrap();
        assert_eq!(recovered.kept, 2);
        assert_eq!(recovered.size, ranges[1].end());
    }
    let last = Bytes::from_static(b"last");
    store
        .append_index(&key(), camera(), last.clone())
        .await
        .unwrap();
    let size = store.seal(&key()).await.unwrap();
    let read = store.read_index(&key(), camera(), size).await.unwrap();
    assert_eq!(read, Some(last));
}

/// A chunk from before chunks had one has no index, however short it is, and
/// another camera's is refused.
#[tokio::test]
async fn an_index_is_its_cameras_and_may_be_absent() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _backend) = store(dir.path(), true);
    write_chunk(&store, &[vec![]]).await;
    let size = store.seal(&key()).await.unwrap();
    let read = store.read_index(&key(), camera(), size).await.unwrap();
    assert_eq!(read, None);

    write_chunk(&store, &[vec![1u8; 8]]).await;
    store
        .append_index(&key(), camera(), Bytes::from_static(b"index"))
        .await
        .unwrap();
    let size = store.seal(&key()).await.unwrap();
    let refused = store.read_index(&key(), CameraId::new(), size).await;
    assert!(
        matches!(
            refused,
            Err(StorageError::Encryption(EncryptionError::WrongScope { .. }))
        ),
        "{refused:?}"
    );
}

/// A fragment opens only at the chunk and offset it was sealed for: the
/// same bytes read as another fragment fail authentication.
#[tokio::test]
async fn a_fragment_does_not_open_at_another_offset() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _backend) = store(dir.path(), true);
    let index = write_chunk(&store, &[vec![1u8; 16], vec![2u8; 16]]).await;
    let path = dir.path().join(SPOOL_SUBDIR).join(KEY);
    let bytes = std::fs::read(&path).unwrap();
    let (first, second) = bytes.split_at(index[0].len as usize);
    std::fs::write(&path, [second, first].concat()).unwrap();
    let err = store
        .read_fragment(&key(), camera(), index[0])
        .await
        .unwrap_err();
    assert!(matches!(err, StorageError::Encryption(_)), "{err:?}");
}

/// Whole objects are sealed whole: the raw backend holds ciphertext, and
/// the store opens it.
#[tokio::test]
async fn whole_objects_are_sealed_with_their_key() {
    let dir = tempfile::tempdir().unwrap();
    let (store, backend) = store(dir.path(), true);
    let init = StorageKey::new("cameras/c/segments/recording-r/init.m4s").unwrap();
    store
        .put_object(
            &init,
            camera(),
            Bytes::from_static(b"init"),
            ContentType::video_mp4(),
        )
        .await
        .unwrap();
    assert_ne!(&backend.get(&init).await.unwrap()[..], b"init");
    assert_eq!(
        &store.get_object(&init, camera()).await.unwrap()[..],
        b"init"
    );
    // Read for another camera, the same object is refused on its key's
    // scope.
    let err = store.get_object(&init, CameraId::new()).await.unwrap_err();
    assert!(
        matches!(
            err,
            StorageError::Encryption(EncryptionError::WrongScope { .. })
        ),
        "{err:?}"
    );
}

/// A range past the end of an open chunk is refused, not read short.
#[tokio::test]
async fn an_open_chunk_refuses_a_range_past_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _backend) = store(dir.path(), false);
    write_chunk(&store, &[vec![1u8; 8]]).await;
    let err = store
        .read_fragment(&key(), camera(), FragmentRange { offset: 4, len: 8 })
        .await
        .unwrap_err();
    assert!(
        matches!(err, StorageError::RangeOutOfBounds { size: 8, .. }),
        "{err:?}"
    );
}

/// The memory spool behaves like the directory spool: appends read back,
/// seal uploads and empties it.
#[tokio::test]
async fn memory_spool_round_trip() {
    let backend: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
    let store = ChunkStore::new(backend.clone(), Spool::memory());
    let index = write_chunk(&store, &[b"ab".to_vec(), b"cde".to_vec()]).await;
    assert_eq!(store.spooled().await.unwrap(), vec![key()]);
    assert_eq!(
        &store
            .read_fragment(&key(), camera(), index[1])
            .await
            .unwrap()[..],
        b"cde"
    );
    assert_eq!(store.seal(&key()).await.unwrap(), 5);
    assert!(store.spooled().await.unwrap().is_empty());
    assert_eq!(&backend.get(&key()).await.unwrap()[..], b"abcde");
}

/// Beginning a chunk that is open is refused, and costs it no byte.
#[tokio::test]
async fn an_open_chunk_is_not_begun_again() {
    let dir = tempfile::tempdir().unwrap();
    let memory = ChunkStore::new(Arc::new(OpendalStorage::memory().unwrap()), Spool::memory());
    for store in [store(dir.path(), false).0, memory] {
        write_chunk(&store, &[b"footage".to_vec()]).await;
        let refused = store.begin(&key()).await.unwrap_err().to_string();
        assert!(refused.contains("exists"), "{refused}");
        assert_eq!(store.seal(&key()).await.unwrap(), 7);
        store.begin(&key()).await.unwrap();
    }
}

/// Appending to a chunk that was never begun is refused.
#[tokio::test]
async fn append_without_begin_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (store, _backend) = store(dir.path(), false);
    let err = store
        .append(&key(), camera(), Bytes::from_static(b"x"))
        .await
        .unwrap_err();
    assert!(matches!(err, StorageError::NotFound { .. }), "{err:?}");
}

/// A chunk sealed from a spool too full for its index is, byte for byte in
/// the clear and as readable when sealed, the one sealed from a spool with
/// room; and it has left the spool.
#[tokio::test]
async fn a_chunk_is_sealed_whole_from_a_full_spool() {
    for encrypted in [false, true] {
        let backend: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let room = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
        let spool = Spool::memory_with_room(room.clone());
        let mut store = ChunkStore::new(backend.clone(), spool);
        if encrypted {
            store = store.with_encryption(Arc::new(Envelope::new(
                Arc::new(StaticVault),
                Arc::new(MemoryDekStore::default()),
            )));
        }
        let fragments = [vec![1; 100], vec![2; 50]];
        let ranges = write_chunk(&store, &fragments).await;
        room.store(ranges[1].end(), std::sync::atomic::Ordering::Relaxed);
        let index = Bytes::from_static(b"what the database says");
        let size = store.seal_with_index(&key(), camera(), index.clone()).await;
        let size = size.unwrap();
        assert!(store.spooled().await.unwrap().is_empty());
        assert_eq!(backend.get(&key()).await.unwrap().len() as u64, size);
        let read = store.read_index(&key(), camera(), size).await.unwrap();
        assert_eq!(read, Some(index));
        for (range, fragment) in ranges.into_iter().zip(fragments) {
            let read = store.read_fragment(&key(), camera(), range).await.unwrap();
            assert_eq!(read, fragment);
        }
    }
}
