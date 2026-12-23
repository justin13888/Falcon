//! One store: comparing its marker with the ledger, and opening it.

use std::sync::Arc;
use std::time::Duration;

use metrics::gauge;
use parking_lot::RwLock;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{error, info, warn};
use uuid::Uuid;

use super::ledger::{StoreLedger, StoreOpen, StoreRecord};
use super::marker::{self, Marker, Slot};
use super::{FOOTAGE_PREFIX, StoreMismatch, StoreRole};
use crate::error::{BackendError, StorageError};
use crate::storage::{Storage, StorageKey};

/// How long an open lasts before the store is opened again. A database
/// restored from a backup is told apart by opens made since the backup, so
/// this bounds how recent a backup can be and go unnoticed. It does not
/// exceed the orphan sweep's default grace, within which footage the
/// restored database does not know is kept anyway.
pub(super) const REOPEN_AFTER: Duration = Duration::from_secs(60 * 60);
/// How long reading or writing a marker may take.
const MARKER_TIMEOUT: Duration = Duration::from_secs(10);
/// Tries at a store another process is opening, and the wait between them.
const BUSY_ATTEMPTS: usize = 20;
const BUSY_WAIT: Duration = Duration::from_millis(250);

/// What the last check of a store found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreStatus {
    /// Not checked yet.
    Unchecked,
    /// This database's store: writes and deletes pass.
    Verified,
    /// Never verified, because the store or the database did not answer.
    Unreachable(String),
    /// Not this database's store, or not in step with it.
    Refused(StoreMismatch),
}

/// What [`StoreIdentity::inspect`] found, changing nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreFinding {
    Verified(StoreRecord),
    /// Not opened yet, and safe to begin: it is empty, or holds footage
    /// this database indexes.
    New,
}

/// What a comparison allows next.
enum Compared {
    /// The database's store, and the key its marker was read whole from.
    Known(StoreRecord, Slot),
    /// No marker, and never opened: a store to begin if its footage is the
    /// database's. It may be recorded already.
    New,
}

#[derive(Debug, Default)]
struct Gate {
    opened_at: Option<Instant>,
    /// Whether the footage of a store without a marker is the database's,
    /// once listed. `false` is kept between checks, so a refused store is
    /// not listed whole at each; `true` lasts one check.
    footage_ours: Option<bool>,
}

/// One persistent store and what is known about its identity.
pub struct StoreIdentity {
    location: String,
    role: StoreRole,
    backend: Arc<dyn Storage>,
    ledger: Arc<dyn StoreLedger>,
    /// Every location configured beside this one.
    configured: Vec<String>,
    status: RwLock<StoreStatus>,
    /// Serializes this process's checks.
    gate: Mutex<Gate>,
}

impl std::fmt::Debug for StoreIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreIdentity")
            .field("location", &self.location)
            .field("role", &self.role)
            .field("status", &*self.status.read())
            .finish_non_exhaustive()
    }
}

impl StoreIdentity {
    /// The store `backend` reaches, recorded in `ledger` under `location`
    /// ([`super::store_location`]). Refuses writes until first checked.
    #[must_use]
    pub fn new(
        location: String,
        role: StoreRole,
        backend: Arc<dyn Storage>,
        ledger: Arc<dyn StoreLedger>,
    ) -> Self {
        Self {
            location,
            role,
            backend,
            ledger,
            configured: Vec::new(),
            status: RwLock::new(StoreStatus::Unchecked),
            gate: Mutex::default(),
        }
    }

    /// Name every store location the configuration holds, this one's
    /// included or not. A store recorded at one of them is still in use
    /// there, so another carrying its marker is a copy, not the store moved.
    #[must_use]
    pub fn with_configured(mut self, mut locations: Vec<String>) -> Self {
        locations.retain(|location| *location != self.location);
        self.configured = locations;
        self
    }

    #[must_use]
    pub fn location(&self) -> &str {
        &self.location
    }

    #[must_use]
    pub fn role(&self) -> StoreRole {
        self.role
    }

    #[must_use]
    pub fn status(&self) -> StoreStatus {
        self.status.read().clone()
    }

    pub(super) fn backend(&self) -> &dyn Storage {
        self.backend.as_ref()
    }

    /// Whether the last check allows a write or a delete.
    pub(super) fn permit(&self) -> Result<(), StorageError> {
        let detail = match &*self.status.read() {
            StoreStatus::Verified => return Ok(()),
            StoreStatus::Refused(cause) => return Err(self.refused(cause.clone())),
            StoreStatus::Unchecked => "it has not been checked yet".to_string(),
            StoreStatus::Unreachable(detail) => detail.clone(),
        };
        Err(StorageError::StoreUnverified {
            store: self.location.clone(),
            detail,
        })
    }

    /// Compare the store with the database, opening it when it is due.
    ///
    /// A store that does not answer keeps the status it had: an outage says
    /// nothing about whose store it is. The caller still gets the error, so
    /// nothing is deleted on an unconfirmed identity.
    ///
    /// # Errors
    ///
    /// [`StorageError::StoreRefused`] on a mismatch, or the error that kept
    /// the store or the database from answering.
    pub async fn check(&self) -> Result<(), StorageError> {
        let mut gate = self.gate.lock().await;
        let outcome = self.check_gated(&mut gate).await;
        self.record(&outcome);
        outcome
    }

    /// Compare the store with the database, changing neither.
    ///
    /// # Errors
    ///
    /// As [`check`](Self::check).
    pub async fn inspect(&self) -> Result<StoreFinding, StorageError> {
        let mut gate = self.gate.lock().await;
        let database = self.ledger.database_id().await?;
        gate.footage_ours = gate.footage_ours.filter(|ours| !ours);
        Ok(match self.compare_listing(database, &mut gate).await? {
            Compared::Known(record, _) => StoreFinding::Verified(record),
            Compared::New => StoreFinding::New,
        })
    }

    /// Make this store the database's, whatever its marker says, keeping
    /// its footage. It gets a new store id, so another copy of it, or the
    /// database it came from, no longer matches it.
    ///
    /// # Errors
    ///
    /// When the store or the database does not answer.
    pub async fn adopt(&self) -> Result<(), StorageError> {
        let mut gate = self.gate.lock().await;
        self.begin(&mut gate).await
    }

    /// Begin an empty store in place of whatever was recorded here: a
    /// replaced or wiped disk.
    ///
    /// # Errors
    ///
    /// [`StoreMismatch::HoldsFootage`] when it is not empty, or as
    /// [`adopt`](Self::adopt).
    pub async fn initialise(&self) -> Result<(), StorageError> {
        let mut gate = self.gate.lock().await;
        if !self.footage().await?.is_empty() {
            return Err(self.refused(StoreMismatch::HoldsFootage));
        }
        self.begin(&mut gate).await
    }

    async fn begin(&self, gate: &mut Gate) -> Result<(), StorageError> {
        let database = self.ledger.database_id().await?;
        let claim = Uuid::now_v7();
        // A process opening the store now would write its marker over the
        // new one: wait for it.
        if let Some(recorded) = self.ledger.at(&self.location).await? {
            let mut attempts = 0..BUSY_ATTEMPTS;
            while !self.ledger.claim(recorded.id, claim).await? {
                if attempts.next().is_none() {
                    return Err(self.busy());
                }
                tokio::time::sleep(BUSY_WAIT).await;
            }
        }
        let id = Uuid::now_v7();
        self.ledger.replace(&self.location, id, claim).await?;
        let written = self.write(&Marker::new(id, database), Slot::Main).await;
        self.ledger.release(id, claim).await?;
        written?;
        *gate = Gate::default();
        let outcome = self.check_gated(gate).await;
        self.record(&outcome);
        outcome
    }

    async fn check_gated(&self, gate: &mut Gate) -> Result<(), StorageError> {
        let database = self.ledger.database_id().await?;
        gate.footage_ours = gate.footage_ours.filter(|ours| !ours);
        for attempt in 0..BUSY_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(BUSY_WAIT).await;
            }
            let record = match self.compare_listing(database, gate).await? {
                Compared::Known(record, _) => record,
                Compared::New => {
                    self.ledger
                        .insert_or_get(&self.location, Uuid::now_v7())
                        .await?
                }
            };
            if gate.opened_at.is_some_and(|at| at.elapsed() < REOPEN_AFTER) {
                return Ok(());
            }
            let known = record.last_open.is_some();
            match self.open(database, record.id, gate).await {
                Ok(true) => {
                    gate.opened_at = Some(Instant::now());
                    return Ok(());
                }
                // Another process is opening it: the comparison already
                // proved a store that was open before.
                Ok(false) if known => return Ok(()),
                Ok(false) => {}
                Err(e @ StorageError::StoreRefused { .. }) => return Err(e),
                // Proved too, and a full or read-only disk must still be
                // evicted from.
                Err(e) if known => {
                    warn!(store = %self.location, error = %e,
                        "could not record a new open of the store; retrying at the next check");
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        Err(self.busy())
    }

    /// Open the store under a claim on it. `false` when another process
    /// holds the claim.
    async fn open(&self, database: Uuid, id: Uuid, gate: &mut Gate) -> Result<bool, StorageError> {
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

    /// [`compare`](Self::compare), also telling a store to begin from one
    /// holding unknown footage. Listing a store can take minutes, so this
    /// is never called under a claim.
    async fn compare_listing(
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
    async fn compare(&self, database: Uuid, gate: &mut Gate) -> Result<Compared, StorageError> {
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

    async fn footage(&self) -> Result<Vec<StorageKey>, StorageError> {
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

    async fn write(&self, marker: &Marker, whole: Slot) -> Result<(), StorageError> {
        self.within(marker.write(self.backend(), whole)).await
    }

    async fn within<T>(
        &self,
        io: impl Future<Output = Result<T, StorageError>>,
    ) -> Result<T, StorageError> {
        tokio::time::timeout(MARKER_TIMEOUT, io)
            .await
            .unwrap_or_else(|_| {
                Err(StorageError::Backend {
                    backend: self.backend.name().to_string(),
                    source: BackendError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "the store's marker did not answer in time",
                    )),
                })
            })
    }

    fn refused(&self, cause: StoreMismatch) -> StorageError {
        StorageError::StoreRefused {
            store: self.location.clone(),
            cause,
        }
    }

    fn busy(&self) -> StorageError {
        StorageError::Ledger(format!(
            "another process is opening store {}",
            self.location
        ))
    }

    /// Keep a check's outcome, logging when it changes.
    fn record(&self, outcome: &Result<(), StorageError>) {
        let mut status = self.status.write();
        let next = match outcome {
            Ok(()) => StoreStatus::Verified,
            Err(StorageError::StoreRefused { cause, .. }) => StoreStatus::Refused(cause.clone()),
            Err(e) => match &*status {
                StoreStatus::Unchecked | StoreStatus::Unreachable(_) => {
                    StoreStatus::Unreachable(e.to_string())
                }
                known => {
                    warn!(store = %self.location, error = %e, "store identity check failed");
                    known.clone()
                }
            },
        };
        gauge!("falcon_storage_identity_refused", "store" => self.location.clone())
            .set(f64::from(u8::from(matches!(next, StoreStatus::Refused(_)))));
        if *status != next {
            match &next {
                StoreStatus::Refused(cause) => error!(store = %self.location, %cause,
                    "store refused: nothing is written to it or deleted from it; \
                     see `falcon store status`"),
                StoreStatus::Unreachable(detail) => {
                    warn!(store = %self.location, %detail, "store could not be verified");
                }
                StoreStatus::Verified => info!(store = %self.location, "store verified"),
                StoreStatus::Unchecked => {}
            }
            *status = next;
        }
    }
}
