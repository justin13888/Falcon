//! Test-only helpers shared across unit tests in this crate.
//!
//! Not part of the public API; gated behind `#[cfg(test)]` so it's only
//! compiled into the test binary.

#![cfg(test)]
#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use falcon_core::{CameraId, CameraState};
use falcon_db::{Camera, CameraRepo};
use falcon_storage::{MemoryStoreLedger, Storage, StoreIdentity, StoreRole};
use jiff::Timestamp;

pub(crate) async fn insert_camera<R: CameraRepo>(repo: &R, id: CameraId) {
    let cam = Camera {
        id,
        name: format!("camera-{id}"),
        url: "synthetic://".into(),
        transport: "tcp".into(),
        state: CameraState::Healthy,
        state_detail: None,
        created_at: Timestamp::now(),
        updated_at: Timestamp::now(),
    };
    repo.create(&cam).await.unwrap();
}

/// `storage`, already another database's store, as the primary store of a
/// new one: refused until adopted (adr/0061).
pub(crate) async fn foreign_store(storage: &Arc<dyn Storage>) -> Arc<StoreIdentity> {
    let store = || {
        StoreIdentity::new(
            "test".into(),
            StoreRole::Primary,
            storage.clone(),
            Arc::new(MemoryStoreLedger::default()),
        )
    };
    store().adopt().await.unwrap();
    Arc::new(store())
}
