//! ONVIF Profile S client — the camera-integration boundary,
//! hand-rolled (adr/0031): a minimal SOAP client instead of a WSDL codegen
//! stack.
//!
//! Surfaces:
//! - [`discovery`] — WS-Discovery multicast probe (SOAP-over-UDP).
//! - [`OnvifClient`] — Device (`GetDeviceInformation`, `GetCapabilities`),
//!   Media (`GetProfiles`, `GetStreamUri`), and Events
//!   (`CreatePullPointSubscription`, `PullMessages`, `Renew`,
//!   `Unsubscribe`).
//!
//! Every surface but Events is a typed library consumed from outside the
//! recording pipeline: `falcon camera doctor` (reference/camera-report-v2.md),
//! and -- for [`discovery`] -- `falcon discover` and
//! `POST /api/discovery`. Events is the exception and the newest surface: the pull-point
//! subscription feeds device-side motion into recording, either as a trigger
//! on the decoding gate or as the gate itself ([`crate::OnvifMotionGate`]).
//! Credentials use the camera-config scheme: a username plus the name of the
//! env var holding the password.

pub mod discovery;

mod client;
mod device;
mod error;
mod events;
mod media;
mod soap;

pub use client::OnvifClient;
pub use device::{Capabilities, DeviceInformation};
pub use discovery::DiscoveredDevice;
pub use error::OnvifError;
pub use events::{MotionNotification, PullPointSubscription, SubscriptionTerm};
pub use media::MediaProfile;
