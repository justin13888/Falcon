//! ONVIF Profile S client (stream/onvif.md) — the camera-integration
//! boundary pinned by architecture.md D7, hand-rolled per philosophy.md T2:
//! a minimal SOAP client instead of a WSDL codegen stack.
//!
//! Surfaces:
//! - [`discovery`] — WS-Discovery multicast probe (SOAP-over-UDP).
//! - [`OnvifClient`] — Device (`GetDeviceInformation`, `GetCapabilities`),
//!   Media (`GetProfiles`, `GetStreamUri`), PTZ (`ContinuousMove`,
//!   `Stop`, `AbsoluteMove`, `RelativeMove`, `GotoPreset`, `GetPresets`),
//!   and Events (`CreatePullPointSubscription`, `PullMessages`, `Renew`,
//!   `Unsubscribe`).
//!
//! Every surface but Events is a typed library consumed from outside the
//! recording pipeline: the PTZ mutations (api/graphql.md), `falcon
//! camera-test` (server/runtime.md), and -- for [`discovery`] -- `falcon
//! discover` and the `discoverCameras` query. Events is the exception and
//! the newest surface: the pull-point subscription feeds device-side motion
//! into recording, either as a trigger on the decoding gate or as the gate
//! itself ([`crate::OnvifMotionGate`], stream/recording.md). Credentials use
//! the camera-config scheme: a username plus the name of the env var
//! holding the password (configuration.md D5).

pub mod discovery;

mod client;
mod device;
mod error;
mod events;
mod media;
mod ptz;
mod soap;

pub use client::OnvifClient;
pub use device::{Capabilities, DeviceInformation};
pub use discovery::DiscoveredDevice;
pub use error::OnvifError;
pub use events::{MotionNotification, PullPointSubscription, SubscriptionTerm};
pub use media::MediaProfile;
pub use ptz::{PanTilt, PtzPreset, PtzVector};
