//! The caller, the build, the audit log and network discovery.

use falcon_core::BuildInfo;
use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::User;
use crate::discovery::DiscoveredDeviceInfo;

/// A component's health.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Up,
    Degraded,
    Down,
}

impl From<falcon_core::HealthStatus> for HealthStatus {
    fn from(s: falcon_core::HealthStatus) -> Self {
        match s {
            falcon_core::HealthStatus::Up => Self::Up,
            falcon_core::HealthStatus::Degraded => Self::Degraded,
            falcon_core::HealthStatus::Down => Self::Down,
        }
    }
}

/// The authenticated caller, as its token describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct Me {
    pub sub: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub roles: Vec<String>,
}

impl From<User> for Me {
    fn from(u: User) -> Self {
        Self {
            sub: u.sub,
            email: u.email,
            name: u.name,
            roles: u.roles,
        }
    }
}

/// The running build, and where to get its source (AGPL-3.0 section 13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct BuildIdentity {
    pub version: String,
    /// The git revision built from, when the build recorded one.
    pub revision: Option<String>,
    /// SPDX licence identifier.
    pub license: String,
    /// Where to obtain the Corresponding Source of this version.
    pub source_url: String,
}

impl From<BuildInfo> for BuildIdentity {
    fn from(b: BuildInfo) -> Self {
        Self {
            version: b.version.to_owned(),
            revision: b.revision.map(str::to_owned),
            license: b.license.to_owned(),
            source_url: b.source_url.to_owned(),
        }
    }
}

/// One administrative action, recorded when it committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct AuditEntry {
    pub id: Uuid,
    pub occurred_at: Timestamp,
    /// `user:<sub>` of whoever acted.
    pub actor: String,
    pub action: String,
    pub resource: String,
    pub resource_id: Option<String>,
}

impl From<falcon_db::AuditLogEntry> for AuditEntry {
    fn from(a: falcon_db::AuditLogEntry) -> Self {
        Self {
            id: a.id.as_uuid(),
            occurred_at: a.occurred_at,
            actor: a.actor,
            action: a.action,
            resource: a.resource,
            resource_id: a.resource_id,
        }
    }
}

/// A device that answered a WS-Discovery probe, as it described itself.
/// Not enriched with identity or stream URIs: that needs ONVIF credentials
/// the API has no safe way to take (`falcon discover` resolves them
/// locally).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct DiscoveredCamera {
    /// The device's stable endpoint reference, when it sent one.
    pub endpoint_reference: Option<String>,
    /// The socket address the reply came from.
    pub address: String,
    /// The ONVIF device-service URL: `onvif_url` in a camera config.
    pub device_url: Option<String>,
    /// The scopes the device advertised (location, hardware, name).
    pub scopes: Vec<String>,
}

impl From<DiscoveredDeviceInfo> for DiscoveredCamera {
    fn from(d: DiscoveredDeviceInfo) -> Self {
        Self {
            endpoint_reference: d.endpoint_reference,
            address: d.address,
            device_url: d.device_url,
            scopes: d.scopes,
        }
    }
}
