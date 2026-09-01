//! ONVIF Profile S client (stream/onvif.md) — the camera-integration
//! boundary pinned by architecture.md D7, hand-rolled per philosophy.md T2:
//! a minimal SOAP client instead of a WSDL codegen stack.
//!
//! Surfaces:
//! - [`discovery`] — WS-Discovery multicast probe (SOAP-over-UDP).
//! - [`OnvifClient`] — Device (`GetDeviceInformation`, `GetCapabilities`),
//!   Media (`GetProfiles`, `GetStreamUri`), and PTZ (`ContinuousMove`,
//!   `Stop`, `AbsoluteMove`, `RelativeMove`, `GotoPreset`, `GetPresets`).
//!
//! Nothing here is wired into the recording pipeline: the client is a typed
//! library consumed by the PTZ mutations (api/graphql.md), `falcon
//! camera-test` (server/runtime.md), and -- for [`discovery`] -- `falcon
//! discover` and the `discoverCameras` query. Credentials use
//! the camera-config scheme: a username plus the name of the env var
//! holding the password (configuration.md D5).

pub mod discovery;

mod client;
mod device;
mod error;
mod media;
mod ptz;
mod soap;

pub use client::OnvifClient;
pub use device::{Capabilities, DeviceInformation};
pub use discovery::DiscoveredDevice;
pub use error::OnvifError;
pub use media::MediaProfile;
pub use ptz::{PanTilt, PtzPreset, PtzVector};
