//! What a stored chunk's own index says (adr/0087). A restore and
//! verification both ask here, so they judge a chunk alike.

use eyre::{Result, WrapErr as _};
use falcon_db::ChunkFootage;
use falcon_record::{camera_of_key, footage_of_index};
use falcon_storage::{ChunkStore, EncryptionError, StorageError, StorageKey};

/// Why an index that makes sense by itself is refused by the rows there are.
pub(super) const ANOTHERS: &str = "its index names footage of another chunk";

/// What a chunk says of itself.
pub(super) enum Indexed {
    Footage(Box<ChunkFootage>),
    /// Sealed under a data key the database lacks.
    Keyless,
    /// Without an index: sealed before chunks carried one, or not ours.
    Absent,
    /// The index does not open or makes no sense, and why.
    Damaged(String),
    /// The chunk is no longer there.
    Gone,
}

/// Read the index of the chunk `key`, stored in `size` bytes.
///
/// # Errors
///
/// When the store cannot be read, which says nothing of the chunk.
pub(super) async fn read_index(media: &ChunkStore, key: &StorageKey, size: u64) -> Result<Indexed> {
    let Some(camera) = camera_of_key(key.as_str()) else {
        return Ok(Indexed::Absent);
    };
    let index = match media.read_index(key, camera, size).await {
        Ok(Some(index)) => index,
        Ok(None) => return Ok(Indexed::Absent),
        Err(StorageError::NotFound { .. }) => return Ok(Indexed::Gone),
        Err(StorageError::Encryption(EncryptionError::UnknownDek(_))) => {
            return Ok(Indexed::Keyless);
        }
        Err(StorageError::Encryption(
            e @ (EncryptionError::OpenFailed
            | EncryptionError::WrongScope { .. }
            | EncryptionError::UnknownFormat(_)
            | EncryptionError::PayloadTooShort { .. }),
        )) => return Ok(Indexed::Damaged(format!("its index does not open: {e}"))),
        Err(e) => return Err(e).wrap_err_with(|| format!("reading the index of {key}")),
    };
    Ok(match footage_of_index(key, camera, size, &index) {
        Ok(footage) => Indexed::Footage(Box::new(footage)),
        Err(e) => Indexed::Damaged(e.to_string()),
    })
}
