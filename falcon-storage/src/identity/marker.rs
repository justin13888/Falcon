//! The marker object a store carries.
//!
//! It is written to two keys, one after the other, and read from whichever
//! is whole: a filesystem write that a crash or a full disk cut short
//! leaves the other key's marker, so a torn write is never mistaken for a
//! foreign or wiped store.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::ledger::StoreOpen;
use crate::error::StorageError;
use crate::storage::{ContentType, Storage, StorageKey};

/// The only marker format this build reads and writes.
const FORMAT: u32 = 1;

/// One of the two keys a marker is kept under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Slot {
    Main,
    Copy,
}

impl Slot {
    pub(super) fn key(self) -> Result<StorageKey, StorageError> {
        StorageKey::new(match self {
            Self::Main => "_falcon/store.json",
            Self::Copy => "_falcon/store.copy.json",
        })
    }

    fn other(self) -> Self {
        match self {
            Self::Main => Self::Copy,
            Self::Copy => Self::Main,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Marker {
    format: u32,
    pub(super) store_id: Uuid,
    pub(super) database_id: Uuid,
    /// The last open both sides completed.
    pub(super) last_open: Option<StoreOpen>,
    /// An open begun here that the database may or may not have recorded.
    pub(super) pending_open: Option<StoreOpen>,
}

/// What a store's marker keys held.
#[derive(Debug)]
pub(super) enum Read {
    Absent,
    /// The marker, and the key it was read whole from.
    Whole(Marker, Slot),
    Unreadable(String),
}

impl Marker {
    pub(super) fn new(store_id: Uuid, database_id: Uuid) -> Self {
        Self {
            format: FORMAT,
            store_id,
            database_id,
            last_open: None,
            pending_open: None,
        }
    }

    /// Whether the database's last completed open of this store is one the
    /// marker accounts for.
    pub(super) fn accounts_for(&self, recorded: Option<StoreOpen>) -> bool {
        self.last_open == recorded || (recorded.is_some() && self.pending_open == recorded)
    }

    /// The highest open the marker names, 0 for none.
    pub(super) fn sequence(&self) -> u64 {
        [self.last_open, self.pending_open]
            .into_iter()
            .flatten()
            .map(|open| open.sequence)
            .max()
            .unwrap_or(0)
    }

    /// Write the marker to both keys, leaving the one `whole` names for
    /// last, so one whole marker exists throughout.
    pub(super) async fn write(
        &self,
        storage: &dyn Storage,
        whole: Slot,
    ) -> Result<(), StorageError> {
        let body = serde_json::to_vec_pretty(self)
            .map(Bytes::from)
            .map_err(|e| StorageError::Ledger(format!("encoding a store marker: {e}")))?;
        for slot in [whole.other(), whole] {
            let content_type = ContentType::new("application/json");
            storage
                .put(&slot.key()?, body.clone(), content_type)
                .await?;
        }
        Ok(())
    }

    fn decode(body: &[u8]) -> Result<Self, String> {
        let marker: Self = serde_json::from_slice(body).map_err(|e| e.to_string())?;
        if marker.format == FORMAT {
            Ok(marker)
        } else {
            Err(format!("unknown marker format {}", marker.format))
        }
    }
}

/// Read a store's marker from the first key that holds a whole one.
pub(super) async fn read(storage: &dyn Storage) -> Result<Read, StorageError> {
    let mut broken = None;
    for slot in [Slot::Main, Slot::Copy] {
        match storage.get(&slot.key()?).await {
            Ok(body) => match Marker::decode(&body) {
                Ok(marker) => return Ok(Read::Whole(marker, slot)),
                Err(detail) => broken = broken.or(Some(detail)),
            },
            Err(StorageError::NotFound { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(broken.map_or(Read::Absent, Read::Unreadable))
}
