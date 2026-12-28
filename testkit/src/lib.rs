//! Shared test fixtures for the Falcon workspace.
//!
//! Anything in here is `pub` and intended for use from `tests/` directories
//! and `#[cfg(test)]` modules. Production code MUST NOT depend on `testkit`.
//!
//! Fixture families:
//!
//! - [`clock`] — [`TestClock`], a manual-advance [`falcon_core::Clock`].
//! - [`config`] — [`ConfigBuilder`] presets for wiring / server tests.
//! - [`camera`] — [`Camera`](falcon_db::Camera) rows + synthetic H.264 Annex-B
//!   frame fixtures.
//! - [`infra`] — [`TestInfra`], the in-memory repositories + storage + bus
//!   bundle.
//! - [`rtsp`] — [`RtspCamera`], an RTSP server over a loopback socket, and
//!   [`SpeakerCamera`], one that is talked to.
//! - [`server`] — [`ServerProcess`], a `falcon serve` child process, and
//!   [`HeldPort`], a port no other test is given.
//! - [`jwt`] — RSA keypair, JWKS document, signed-token builder, and a
//!   `wiremock`-backed OIDC issuer for auth tests.

// A dev-only fixture crate: panicking / unwrapping in fixtures is intentional
// (a failed fixture is a test-setup bug that should fail loudly), so the
// workspace lint wall's cautions don't apply here.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

pub mod camera;
pub mod clock;
pub mod config;
pub mod infra;
pub mod jwt;
pub mod keys;
#[cfg(unix)]
pub mod postgres;
pub mod rtsp;
pub mod server;

pub use camera::{
    access_units, camera_row, idr_access_unit, media_frame, non_idr_access_unit, pps, sps,
    stream_parameters, synthetic_ingest,
};
pub use clock::TestClock;
pub use config::{ConfigBuilder, camera_record, synthetic_camera_config, write_import};
pub use infra::{InfraError, TestInfra};
pub use jwt::{
    EC_CRV, EC_KID, EC_PRIVATE_KEY_PEM, EC_X, EC_Y, ED_KID, ED_PRIVATE_KEY_PEM, ED_X, JWKS_E,
    JWKS_N, KID, MockIssuer, RSA_PRIVATE_KEY_PEM, TokenBuilder, jwks, signed_token,
};
pub use keys::{FixedKeyVault, MissingKeyVault, credential_sealer, envelope_over};
#[cfg(unix)]
pub use postgres::PostgresDatabase;
pub use rtsp::{AccessUnit, Backchannel, Heard, RtspCamera, SpeakerCamera, split_annex_b};
pub use server::{HeldPort, ServerProcess};
