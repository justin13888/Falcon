//! Zones and privacy masks.

use falcon_core::{MaskConfig, ZoneConfig};
use kynos::prelude::*;
use serde::{Deserialize, Serialize};

/// One zone: a polygon in normalized `[0, 1]` frame coordinates, origin
/// top-left (stream/recording.md "Per-camera polygon zones"), with the
/// object filters that make a review item an alert (adr/0038).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct CameraZone {
    pub name: String,
    /// `[x, y]` vertices, at least three, every coordinate in `[0, 1]`.
    pub polygon: Vec<[f64; 2]>,
    /// The fraction of the zone that must change to fire, in `(0, 1]`.
    /// Absent inherits the camera's `motion_sensitivity`.
    pub sensitivity: Option<f64>,
    /// Object labels the zone counts. Absent or empty counts every label.
    pub objects: Option<Vec<String>>,
    /// The smallest object the zone counts, as a fraction of the frame's
    /// area in `[0, 1)`. Absent is `0`: any size.
    pub min_area: Option<f64>,
    /// Seconds an object must stay in the zone before it counts, in
    /// `[0, 86400]`. Absent is `0`: on entry.
    pub loitering_seconds: Option<f64>,
}

impl From<&ZoneConfig> for CameraZone {
    fn from(z: &ZoneConfig) -> Self {
        Self {
            name: z.name.clone(),
            polygon: z.polygon.clone(),
            sensitivity: z.sensitivity.map(f64::from),
            objects: Some(z.objects.clone()),
            min_area: Some(f64::from(z.min_area)),
            loitering_seconds: Some(z.loitering_seconds),
        }
    }
}

/// One analysis mask: a polygon in normalized `[0, 1]` frame coordinates
/// whose pixels analysis never sees (adr/0038). Recorded footage is not
/// masked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct CameraMask {
    pub name: String,
    /// `[x, y]` vertices, at least three, every coordinate in `[0, 1]`.
    pub polygon: Vec<[f64; 2]>,
}

impl From<&MaskConfig> for CameraMask {
    fn from(m: &MaskConfig) -> Self {
        Self {
            name: m.name.clone(),
            polygon: m.polygon.clone(),
        }
    }
}
