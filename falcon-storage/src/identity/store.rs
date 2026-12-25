//! One store: comparing its marker with the ledger, and opening it.

mod compare;
mod open;

use std::sync::Arc;
use std::time::Duration;

use metrics::gauge;
use parking_lot::RwLock;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{error, info, warn};
use uuid::Uuid;

use super::ledger::{StoreLedger, StoreRecord};
use super::marker::{Marker, Slot};
use super::{StoreMismatch, StoreRole};
use crate::error::{BackendError, StorageError};
use crate::storage::Storage;

use compare::Compared;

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
