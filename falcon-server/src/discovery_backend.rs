//! The composition root's [`DiscoveryBackend`]: the `discoverCameras` query
//! over `falcon_stream`'s WS-Discovery probe.
//!
//! Thin by design. The API contract deliberately returns only what devices
//! broadcast about themselves (see `falcon-api`'s `discovery` module for
//! why credentials cannot safely reach this path), so this adapter probes
//! and maps -- no ONVIF calls, no config, no state.

use std::time::Duration;

use async_trait::async_trait;
use falcon_api::{DiscoveredDeviceInfo, DiscoveryBackend, DiscoveryError};
use falcon_stream::discovery;

/// Probes the local network over WS-Discovery multicast.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct OnvifDiscoveryBackend;

#[async_trait]
impl DiscoveryBackend for OnvifDiscoveryBackend {
    async fn discover(
        &self,
        timeout: Duration,
    ) -> Result<Vec<DiscoveredDeviceInfo>, DiscoveryError> {
        let devices = discovery::discover(timeout)
            .await
            .map_err(|e| DiscoveryError::Probe(e.to_string()))?;
        Ok(devices
            .into_iter()
            .map(|d| DiscoveredDeviceInfo {
                endpoint_reference: d.endpoint_reference,
                address: d.from.to_string(),
                device_url: d.xaddrs.first().map(ToString::to_string),
                scopes: d.scopes,
            })
            .collect())
    }
}
