//! Encrypted, redundant segment storage end to end.
//!
//! ```text
//! cargo run -p falcon-storage --example encrypted_segments
//! ```
//!
//! Falcon writes segment bytes through a stack of `Storage` decorators
//! rather than one backend: `RedundantStorage` fans out to a primary plus
//! fallbacks and replicas, and `EncryptedStorage` seals every object on the
//! way in ([storage/interface.md], [storage/encryption.md],
//! [storage/redundancy.md]). Because each layer implements the same trait,
//! the recorder above them sees a plain `put`/`get`.
//!
//! Two properties are worth seeing rather than reading:
//!
//! 1. **The bytes at rest are not the bytes you wrote**, and the plaintext
//!    is not recoverable from them without the key.
//! 2. **Ciphertext is bound to its storage key** through the AEAD's
//!    associated data, so an object moved or renamed underneath Falcon
//!    fails authentication instead of decrypting into something plausible.

use std::sync::Arc;

use bytes::Bytes;
use falcon_storage::{
    ChaCha20Encryption, ContentType, EncryptedStorage, FileKeyVault, KeyVault, OpendalStorage,
    Storage, StorageKey,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A 32-byte master key on disk, which is what `FileKeyVault` reads.
    // Production generates one with `falcon generate-key` and delivers it
    // through the environment or a mounted file -- never from source, and
    // never through `env::set_var`, which the workspace's
    // `unsafe_code = "forbid"` rules out anyway.
    let dir = tempfile::tempdir()?;
    let key_file = dir.path().join("master.key");
    std::fs::write(&key_file, [7u8; 32])?;
    let vault: Arc<dyn KeyVault> = Arc::new(FileKeyVault::new(key_file));

    // The stack the recorder sees as one `Storage`.
    let raw: Arc<dyn Storage> = Arc::new(OpendalStorage::memory()?);
    let encrypted = EncryptedStorage::new(raw.clone(), Arc::new(ChaCha20Encryption::new(vault)));

    let key_path = StorageKey::new("cameras/demo/segments/recording-1/seg-00000001.m4s")?;
    let plaintext = Bytes::from_static(b"...fragmented mp4 bytes...");

    encrypted
        .put(&key_path, plaintext.clone(), ContentType::new("video/mp4"))
        .await?;

    // 1. What actually landed is longer than what we wrote: a 24-byte
    //    XChaCha20 nonce, the ciphertext, and a 16-byte Poly1305 tag.
    let at_rest = raw.get(&key_path).await?;
    println!("plaintext {} bytes", plaintext.len());
    println!(
        "at rest   {} bytes (nonce + ciphertext + tag)",
        at_rest.len()
    );
    println!(
        "recognisable on disk: {}",
        at_rest.windows(4).any(|w| w == b"mp4b")
    );

    // Reading back through the same stack returns exactly what went in.
    let round_tripped = encrypted.get(&key_path).await?;
    assert_eq!(round_tripped, plaintext);
    println!("round trip through EncryptedStorage: identical");

    // 2. Move the ciphertext to a different key underneath Falcon. The
    //    storage key is the AEAD's associated data, so authentication fails
    //    rather than yielding garbage that looks like a segment.
    let moved = StorageKey::new("cameras/demo/segments/recording-1/seg-00000002.m4s")?;
    raw.put(&moved, at_rest, ContentType::new("video/mp4"))
        .await?;
    match encrypted.get(&moved).await {
        Ok(_) => println!("UNEXPECTED: a relocated object authenticated"),
        Err(e) => println!("relocated object rejected: {e}"),
    }

    Ok(())
}
