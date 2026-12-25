//! Opening a store: claiming an unmarked one, or refusing another's.

use tracing::{info, warn};
use uuid::Uuid;

use super::compare::Compared;
use super::{Gate, StoreIdentity};
use crate::error::StorageError;
use crate::identity::ledger::StoreOpen;
use crate::identity::marker::{Marker, Slot};

impl StoreIdentity {
    /// Open the store under a claim on it. `false` when another process
    /// holds the claim.
    pub(super) async fn open(
        &self,
        database: Uuid,
        id: Uuid,
        gate: &mut Gate,
    ) -> Result<bool, StorageError> {
        let claim = Uuid::now_v7();
        if !self.ledger.claim(id, claim).await? {
            return Ok(false);
        }
        let opened = self.open_claimed(database, id, claim, gate).await;
        // An unreleased claim goes stale by itself.
        if let Err(e) = self.ledger.release(id, claim).await {
            warn!(store = %self.location, error = %e, "could not release the claim on a store");
        }
        opened
    }

    /// The three steps: pending in the marker, complete in the database,
    /// complete in the marker.
    async fn open_claimed(
        &self,
        database: Uuid,
        id: Uuid,
        claim: Uuid,
        gate: &mut Gate,
    ) -> Result<bool, StorageError> {
        // Compared again, as another process may have opened it before the
        // claim; none can while it is held. Nothing is listed here, since
        // that can outlast the claim: the comparison before it did.
        let (previous, whole) = match self.compare(database, gate).await? {
            Compared::Known(record, _) if record.id != id => return Ok(false),
            Compared::Known(record, whole) => {
                if record.location != self.location {
                    info!(from = %record.location, to = %self.location, "store moved");
                    self.ledger.relocate(id, &self.location).await?;
                }
                (record.last_open, whole)
            }
            Compared::New if gate.footage_ours != Some(true) => return Ok(false),
            Compared::New => (None, Slot::Main),
        };
        let open = StoreOpen {
            sequence: previous.map_or(0, |o| o.sequence).saturating_add(1),
            id: Uuid::now_v7(),
        };
        let mut marker = Marker::new(id, database);
        marker.last_open = previous;
        marker.pending_open = Some(open);
        self.write(&marker, whole).await?;
        if !self.ledger.complete_open(id, claim, open).await? {
            return Ok(false);
        }
        marker.last_open = Some(open);
        marker.pending_open = None;
        self.write(&marker, Slot::Main).await?;
        Ok(true)
    }
}
