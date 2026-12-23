//! What `/readyz` checks once startup is done: the database, storage, the
//! stores' identity (adr/0060) and camera ownership. Never disk (adr/0017).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use falcon_db::Repositories;
use falcon_storage::{Storage, StorageKey, StoreIdentities, StoreStatus};

/// Outcome of a single readiness dependency check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    /// The dependency is unusable; the string is a human-readable detail.
    Failed(String),
}

/// Per-dependency outcomes produced by a [`ReadinessProbe`]. Ready iff every
/// check is [`CheckStatus::Ok`].
#[derive(Debug, Clone, Default)]
pub struct ReadinessReport {
    pub checks: BTreeMap<String, CheckStatus>,
}

impl ReadinessReport {
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.checks.values().all(|s| matches!(s, CheckStatus::Ok))
    }
}

/// How many cameras this process owns, and whether any camera needs an
/// owner at all.
///
/// Until per-camera leases exist (adr/0007), a process owns every camera it
/// runs a chain for, so `owned` is the number of running chains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraOwnership {
    /// Cameras whose recording this process holds.
    pub owned: usize,
    /// Whether any camera is configured, and so needs an owner.
    pub any_expected: bool,
}

impl CameraOwnership {
    /// Ready when this process owns at least one camera, or none is
    /// expected (adr/0017).
    #[must_use]
    pub fn is_ready(self) -> bool {
        self.owned > 0 || !self.any_expected
    }
}

/// A boxed future, as the probe closures return.
pub type ProbeFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Reports this process's [`CameraOwnership`], or why it could not.
pub type OwnershipProbe =
    Arc<dyn Fn() -> ProbeFuture<Result<CameraOwnership, String>> + Send + Sync>;

/// A closure that probes live dependencies and reports each check's outcome.
/// Built by the composition root via [`readiness_probe`].
pub type ReadinessProbe = Arc<dyn Fn() -> ProbeFuture<ReadinessReport> + Send + Sync>;

/// Build the readiness probe from the runtime dependency handles. It runs a
/// lightweight database query through the pool (`database`), a storage
/// `head` on a sentinel key (`storage`: a missing sentinel still proves the
/// backend is reachable; only an error fails), the last identity check of
/// every store (`stores`), and `ownership` (`cameras`).
/// There is no disk check (adr/0017).
#[must_use]
pub fn readiness_probe(
    repos: Repositories,
    storage: Arc<dyn Storage>,
    stores: StoreIdentities,
    ownership: OwnershipProbe,
) -> ReadinessProbe {
    Arc::new(move || {
        let repos = repos.clone();
        let storage = storage.clone();
        let stores = stores.clone();
        let ownership = ownership.clone();
        Box::pin(async move {
            let mut checks = BTreeMap::new();

            let database = match repos.cameras.list(1, 0).await {
                Ok(_) => CheckStatus::Ok,
                Err(e) => CheckStatus::Failed(e.to_string()),
            };
            checks.insert("database".to_string(), database);

            let storage_status = match StorageKey::new("_falcon/readiness-probe") {
                Ok(sentinel) => match storage.head(&sentinel).await {
                    Ok(_) => CheckStatus::Ok,
                    Err(e) => CheckStatus::Failed(e.to_string()),
                },
                Err(e) => CheckStatus::Failed(e.to_string()),
            };
            checks.insert("storage".to_string(), storage_status);

            checks.insert("stores".to_string(), stores_status(&stores));

            checks.insert("cameras".to_string(), ownership_status(ownership().await));

            ReadinessReport { checks }
        })
    })
}

/// Fails when a store is not the one the database records in, naming each.
/// One that never answered is the `storage` check's to report, if it is
/// the one being read.
fn stores_status(stores: &StoreIdentities) -> CheckStatus {
    let refused: Vec<String> = stores
        .iter()
        .filter_map(|store| match store.status() {
            StoreStatus::Refused(cause) => Some(format!("{}: {cause}", store.location())),
            _ => None,
        })
        .collect();
    if refused.is_empty() {
        CheckStatus::Ok
    } else {
        CheckStatus::Failed(refused.join("; "))
    }
}

pub(super) fn ownership_status(ownership: Result<CameraOwnership, String>) -> CheckStatus {
    match ownership {
        Ok(o) if o.is_ready() => CheckStatus::Ok,
        Ok(_) => CheckStatus::Failed("cameras are configured but this process owns none".into()),
        Err(detail) => CheckStatus::Failed(detail),
    }
}
