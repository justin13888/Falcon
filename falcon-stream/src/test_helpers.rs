//! Test-only helpers shared across unit tests in this crate.
//!
//! Not part of the public API; gated behind `#[cfg(test)]` so it's only
//! compiled into the test binary.

#![cfg(test)]
#![allow(clippy::unwrap_used)]

use chrono::Utc;
use falcon_core::CameraId;
use falcon_db::{Camera, CameraDbState, CameraRepo};

pub(crate) async fn insert_camera<R: CameraRepo>(repo: &R, id: CameraId) {
    let cam = Camera {
        id,
        name: format!("camera-{id}"),
        url: "synthetic://".into(),
        transport: "tcp".into(),
        state: CameraDbState::Healthy,
        state_detail: None,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    repo.create(&cam).await.unwrap();
}
