//! Envelope encryption end to end: seal, range-read, rotate (adr/0051).
//!
//! ```text
//! cargo run -p falcon-storage --example encrypted_segments
//! ```
//!
//! The master key (KEK) never seals footage. It wraps per-camera, per-day
//! data keys (DEKs), which the server keeps in its database's `data_keys`
//! table (here a `MemoryDekStore`). Three properties are worth seeing
//! rather than reading:
//!
//! 1. **A fragment decrypts from its own byte range**: each fragment of a
//!    chunk is sealed alone, so a ranged read of it is all a reader needs.
//! 2. **Ciphertext is bound to where it was written**: a fragment moved to
//!    another offset, chunk or camera fails authentication instead of
//!    decrypting into something plausible.
//! 3. **Rotating the master key rewrites no footage**: `rotate` re-wraps
//!    the DEKs, and a server holding only the new key reads old footage.

// A demonstration: it prints.
#![allow(clippy::print_stdout)]

use std::sync::Arc;

use bytes::Bytes;
use falcon_core::CameraId;
use falcon_storage::{
    ChunkStore, DekStore, ENVELOPE_OVERHEAD, Envelope, FileKeyVault, FragmentRange, KeyVault,
    MemoryDekStore, OpendalStorage, SecretKey, Spool, Storage, StorageKey, rotate,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A 32-byte master key on disk, which is what `FileKeyVault` reads.
    // Production generates one with `falcon generate-key` and delivers it
    // through the environment or a mounted file, never from source.
    let dir = tempfile::tempdir()?;
    let old_key_file = dir.path().join("old.key");
    std::fs::write(&old_key_file, [7u8; 32])?;
    let old_vault: Arc<dyn KeyVault> = Arc::new(FileKeyVault::new(&old_key_file));

    let deks = Arc::new(MemoryDekStore::default());
    let backend: Arc<dyn Storage> = Arc::new(OpendalStorage::memory()?);
    let envelope = Arc::new(Envelope::new(old_vault, deks.clone()));
    let store = ChunkStore::new(backend.clone(), Spool::memory()).with_encryption(envelope);

    // Three fragments of one camera's chunk, each sealed alone.
    let camera = CameraId::new();
    let chunk = StorageKey::new("cameras/demo/segments/recording-1/chunk-00000000.chunk")?;
    store.begin(&chunk).await?;
    let mut index: Vec<FragmentRange> = Vec::new();
    for second in 0..3u8 {
        let fragment = Bytes::from(vec![second; 1000]);
        index.push(store.append(&chunk, camera, fragment).await?);
    }
    store.seal(&chunk).await?;
    println!("each fragment stores {ENVELOPE_OVERHEAD} bytes of header and tag: {index:?}");
    println!("data keys made: {}", deks.list().await?.len());

    // 1. One ranged read of the middle fragment's bytes opens it.
    let middle = index.get(1).copied().ok_or("three fragments")?;
    let opened = store.read_fragment(&chunk, camera, middle).await?;
    println!(
        "fragment 1 from bytes {}..{}: {} bytes of plaintext",
        middle.offset,
        middle.end(),
        opened.len()
    );

    // 2. The same bytes copied to the front of another chunk do not open.
    let stored = backend.get_range(&chunk, middle.offset, middle.len).await?;
    let elsewhere = StorageKey::new("cameras/demo/segments/recording-1/chunk-00000099.chunk")?;
    backend
        .put(
            &elsewhere,
            stored,
            falcon_storage::ContentType::octet_stream(),
        )
        .await?;
    let moved = FragmentRange {
        offset: 0,
        len: middle.len,
    };
    match store.read_fragment(&elsewhere, camera, moved).await {
        Ok(_) => println!("UNEXPECTED: a fragment moved to another chunk opened"),
        Err(e) => println!("moved fragment rejected: {e}"),
    }

    // 2b. Read in place for another camera, it is refused on its data
    //     key's scope before any decryption.
    match store.read_fragment(&chunk, CameraId::new(), middle).await {
        Ok(_) => println!("UNEXPECTED: another camera read this camera's fragment"),
        Err(e) => println!("another camera's read rejected: {e}"),
    }

    // 3. Rotate to a new master key. The chunk is not touched; a store
    //    holding only the new key reads it.
    let old = SecretKey::from_slice(&[7u8; 32])?;
    let new = SecretKey::generate();
    let before = backend.get(&chunk).await?;
    let rotation = rotate(deks.as_ref(), &old, &new).await?;
    println!(
        "rotated {} -> {}: {} data key(s) re-wrapped",
        rotation.from, rotation.to, rotation.rewrapped
    );
    assert_eq!(
        backend.get(&chunk).await?,
        before,
        "footage is not rewritten"
    );

    let new_key_file = dir.path().join("new.key");
    std::fs::write(&new_key_file, new.as_bytes())?;
    let rotated = ChunkStore::new(backend.clone(), Spool::memory()).with_encryption(Arc::new(
        Envelope::new(Arc::new(FileKeyVault::new(&new_key_file)), deks.clone()),
    ));
    let reopened = rotated.read_fragment(&chunk, camera, middle).await?;
    assert_eq!(reopened, opened);
    println!("old footage opens under the new master key: identical");
    Ok(())
}
