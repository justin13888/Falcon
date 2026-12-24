//! The camera check's bridge to the camera doctor (adr/0078).
//!
//! A seam like [`DiscoveryBackend`](crate::DiscoveryBackend): the server
//! implements it over the doctor `falcon camera doctor` runs, and nothing of
//! the ingest, recorder or decoder it needs reaches this crate.

use async_trait::async_trait;
use falcon_core::{CameraPassword, RtspTransport};
use url::Url;

use crate::types::CameraCheck;

/// The camera to check: one not added yet, so nothing of it is stored.
pub struct CameraCheckTarget {
    /// An `rtsp://` URL without credentials in it.
    pub url: Url,
    pub substream_url: Option<Url>,
    /// `None` skips the ONVIF checks.
    pub onvif_url: Option<Url>,
    pub transport: RtspTransport,
    pub credentials: Option<(String, CameraPassword)>,
}

impl std::fmt::Debug for CameraCheckTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraCheckTarget").finish_non_exhaustive()
    }
}

/// Why a camera could not be checked. One that fails its checks is a
/// [`CameraCheck`], not an error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CameraCheckError {
    #[error("camera checks are not available in this deployment")]
    Unavailable,
    #[error("another camera is being checked; try again when it is done")]
    Busy,
    #[error("the check did not finish in time")]
    TimedOut,
    /// The server's own failure, kept from the client.
    #[error("{0}")]
    Failed(String),
}

/// Runs a camera through ingest, recording and analysis without adding it.
#[async_trait]
pub trait CameraChecker: Send + Sync {
    /// Dropping the future ends the check.
    async fn check(&self, target: CameraCheckTarget) -> Result<CameraCheck, CameraCheckError>;
}

/// A server that cannot check cameras, and says so rather than passing them.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoCameraCheck;

#[async_trait]
impl CameraChecker for NoCameraCheck {
    async fn check(&self, _target: CameraCheckTarget) -> Result<CameraCheck, CameraCheckError> {
        Err(CameraCheckError::Unavailable)
    }
}
