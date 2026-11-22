//! The GraphQL discovery query's bridge to WS-Discovery.
//!
//! A seam like [`CameraLifecycle`](crate::CameraLifecycle): one
//! implementation per composition root, a no-op for tests, and no ONVIF
//! types in the schema layer.
//!
//! **Results are deliberately unenriched.** The CLI (`falcon discover`)
//! resolves each device's identity and RTSP stream URI, but that needs
//! ONVIF credentials, and there is nowhere safe for this query to get them:
//! camera credentials in Falcon are per-camera and env-indirect
//! (configuration.md D5), an unconfigured camera has none by definition,
//! and accepting them as query arguments would put camera passwords through
//! a request path that gets logged. So the API returns what a device
//! broadcasts about itself — enough to pre-fill an `onvif_url` and stop an
//! operator hunting for an IP — and full resolution stays in the CLI, where
//! the password lives in an environment variable on the operator's own
//! machine.

use async_trait::async_trait;
use std::time::Duration;

/// One device that answered a probe, as WS-Discovery describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDeviceInfo {
    pub endpoint_reference: Option<String>,
    pub address: String,
    pub device_url: Option<String>,
    pub scopes: Vec<String>,
}

/// Errors a discovery probe can report to the schema layer.
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("discovery is not available in this deployment")]
    Unavailable,
    #[error("discovery probe failed: {0}")]
    Probe(String),
}

/// Runs a WS-Discovery probe on behalf of the API.
#[async_trait]
pub trait DiscoveryBackend: Send + Sync {
    /// Probe the local network and collect replies until `timeout`.
    async fn discover(
        &self,
        timeout: Duration,
    ) -> Result<Vec<DiscoveredDeviceInfo>, DiscoveryError>;
}

/// The no-op backend: reports that discovery is unavailable rather than
/// pretending the network is empty. An operator seeing "no cameras found"
/// would go looking at switches and VLANs; they should be told the server
/// cannot probe at all.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoDiscovery;

#[async_trait]
impl DiscoveryBackend for NoDiscovery {
    async fn discover(
        &self,
        _timeout: Duration,
    ) -> Result<Vec<DiscoveredDeviceInfo>, DiscoveryError> {
        Err(DiscoveryError::Unavailable)
    }
}
