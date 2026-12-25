//! Whether a store's marker and listing match what the ledger expects.

use uuid::Uuid;

use super::{BUSY_ATTEMPTS, Gate, StoreIdentity};
use crate::error::StorageError;
use crate::identity::ledger::StoreRecord;
use crate::identity::marker::{self, Slot};
use crate::identity::{FOOTAGE_PREFIX, StoreMismatch};
use crate::storage::StorageKey;

/// What a comparison allows next.
pub(super) enum Compared {
    /// The database's store, and the key its marker was read whole from.
    Known(StoreRecord, Slot),
    /// No marker, and never opened: a store to begin if its footage is the
    /// database's. It may be recorded already.
    New,
}

impl StoreIdentity {
    /// [`compare`](Self::compare), also telling a store to begin from one
    /// holding unknown footage. Listing a store can take minutes, so this
    /// is never called under a claim.
    pub(super) async fn compare_listing(
        &self,
        database: Uuid,
        gate: &mut Gate,
    ) -> Result<Compared, StorageError> {
        let compared = self.compare(database, gate).await?;
        if matches!(compared, Compared::New) {
            let ours = match gate.footage_ours {
                Some(ours) => ours,
                None => self.footage_is_ours().await?,
            };
            gate.footage_ours = Some(ours);
            if !ours {
                return Err(self.refused(StoreMismatch::UnknownFootage));
            }
        }
        Ok(compared)
    }

    /// Whose store this is, by its marker and the ledger.
    pub(super) async fn compare(
        &self,
        database: Uuid,
        gate: &mut Gate,
    ) -> Result<Compared, StorageError> {
        let (found, recorded) = self.read_both().await?;
        let (marker, whole) = match found {
            marker::Read::Whole(marker, whole) => (marker, whole),
            // Unless this database recorded the store and never finished
            // opening it: then the torn marker is its own first one.
            marker::Read::Unreadable(detail)
                if recorded.as_ref().is_none_or(|r| r.last_open.is_some()) =>
            {
                return Err(self.refused(StoreMismatch::Unreadable(detail)));
            }
            marker::Read::Absent if recorded.as_ref().is_some_and(|r| r.last_open.is_some()) => {
                return Err(self.refused(StoreMismatch::Missing));
            }
            marker::Read::Absent | marker::Read::Unreadable(_) => {
                // Never opened: a new store, or one from before markers.
                return Ok(Compared::New);
            }
        };
        gate.footage_ours = None;
        if marker.database_id != database {
            return Err(self.refused(StoreMismatch::ForeignDatabase(marker.database_id)));
        }
        let record = match recorded {
            Some(expected) if expected.id != marker.store_id => {
                return Err(self.refused(StoreMismatch::Swapped {
                    expected: expected.id,
                    found: marker.store_id,
                }));
            }
            Some(expected) => expected,
            // A location not seen before: a store that moved, if known, or a
            // copy of one still in use where it is recorded.
            None => {
                let moved =
                    self.ledger.get(marker.store_id).await?.ok_or_else(|| {
                        self.refused(StoreMismatch::UnknownStore(marker.store_id))
                    })?;
                if self.configured.contains(&moved.location) {
                    return Err(self.refused(StoreMismatch::Copied(moved.location)));
                }
                moved
            }
        };
        if marker.accounts_for(record.last_open) {
            return Ok(Compared::Known(record, whole));
        }
        let store = marker.sequence();
        let database = record.last_open.map_or(0, |open| open.sequence);
        Err(self.refused(match store.cmp(&database) {
            std::cmp::Ordering::Greater => StoreMismatch::DatabaseOlder { database, store },
            std::cmp::Ordering::Less => StoreMismatch::StoreOlder { database, store },
            std::cmp::Ordering::Equal => StoreMismatch::Diverged(store),
        }))
    }

    /// The marker and the record of this location, read while the record did
    /// not change: an open completing in between would make a pair that
    /// never held together look like a mismatch.
    async fn read_both(&self) -> Result<(marker::Read, Option<StoreRecord>), StorageError> {
        let mut before = self.ledger.at(&self.location).await?;
        for _ in 0..BUSY_ATTEMPTS {
            let found = self.within(marker::read(self.backend())).await?;
            let after = self.ledger.at(&self.location).await?;
            if before == after {
                return Ok((found, after));
            }
            before = after;
        }
        Err(self.busy())
    }

    pub(super) async fn footage(&self) -> Result<Vec<StorageKey>, StorageError> {
        let listed = self
            .backend
            .list(FOOTAGE_PREFIX.to_string(), None, usize::MAX)
            .await?;
        Ok(listed.into_iter().map(|object| object.key).collect())
    }

    async fn footage_is_ours(&self) -> Result<bool, StorageError> {
        let footage = self.footage().await?;
        Ok(footage.is_empty() || self.ledger.knows_any(&footage).await?)
    }
}
