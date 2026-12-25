//! Chunked recording end to end: append, read, seal, crash, recover.
//!
//! ```text
//! cargo run -p falcon-storage --example chunked_recording
//! ```
//!
//! Footage is stored as chunks of about a minute, each the concatenation of
//! two-second fMP4 fragments (adr/0036). A chunk grows in a local spool and
//! is uploaded whole when sealed, so the backend sees one write per minute
//! per camera. The fragment index (here a `Vec`, in Falcon the `segments`
//! table) names each fragment's byte range, which is all a reader needs.

// A demonstration: it prints, and indexes the ranges it just wrote.
#![allow(clippy::print_stdout, clippy::indexing_slicing)]

use std::sync::Arc;

use bytes::Bytes;
use falcon_core::CameraId;
use falcon_storage::{ChunkStore, OpendalStorage, Spool, Storage, StorageKey};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let spool_dir = tempfile::tempdir()?;
    let backend: Arc<dyn Storage> = Arc::new(OpendalStorage::memory()?);
    let spool = Spool::dir(spool_dir.path());
    let store = ChunkStore::new(backend.clone(), spool.clone());
    let camera = CameraId::new();

    // An open chunk: fragments land in the spool and are readable at once,
    // which is how the live edge is served before the chunk is uploaded.
    let chunk = StorageKey::new("cameras/demo/segments/recording-1/chunk-00000000.chunk")?;
    store.begin(&chunk).await?;
    let mut index = Vec::new();
    for second in 0..3u8 {
        let fragment = Bytes::from(vec![second; 1000 + usize::from(second)]);
        index.push(store.append(&chunk, camera, fragment).await?);
    }
    println!("index after three fragments: {index:?}");
    println!(
        "fragment 1 from the spool: {} bytes",
        store.read_fragment(&chunk, camera, index[1]).await?.len()
    );

    // Sealing uploads the chunk in one write; reads become ranged reads.
    let size = store.seal(&chunk).await?;
    println!("sealed: one object of {size} bytes in the backend");
    println!(
        "fragment 2 from the backend: {} bytes",
        store.read_fragment(&chunk, camera, index[2]).await?.len()
    );

    // A crash mid-chunk: the spool entry is cut part-way through the last
    // fragment. Recovery keeps the fragments that survived whole.
    let crashed = StorageKey::new("cameras/demo/segments/recording-1/chunk-00000003.chunk")?;
    store.begin(&crashed).await?;
    let mut crashed_index = Vec::new();
    for _ in 0..3 {
        crashed_index.push(
            store
                .append(&crashed, camera, Bytes::from(vec![9u8; 500]))
                .await?,
        );
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(
            spool
                .entry_path(&crashed)
                .ok_or("a directory spool has entry paths")?,
        )?
        .set_len(1_200)?;
    let recovered = store.recover(&crashed, camera, &crashed_index).await?;
    println!(
        "recovered {} of {} fragments ({} bytes) from {:?}",
        recovered.kept,
        crashed_index.len(),
        recovered.size,
        recovered.source
    );
    Ok(())
}
