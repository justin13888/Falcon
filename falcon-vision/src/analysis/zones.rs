//! Zone object filters (adr/0038): which tracked objects count in which of
//! a camera's zones.
//!
//! An object is in a zone when the bottom centre of its box, where it
//! stands, falls inside the zone's raster at the frame's size. It counts
//! there once its label passes the zone's `objects`, its box covers at
//! least `min_area` of the frame, and it has stayed in the zone for
//! `loitering_seconds` of media time. Failing any of those, or leaving,
//! restarts the wait. Rasters are built once per frame size.

use std::collections::HashMap;
use std::time::Duration;

use falcon_core::{ZoneConfig, ZoneMask, rasterize_polygon};

use super::tracker::Track;

/// A camera's zones and how long each tracked object has been in each.
#[derive(Debug, Default)]
pub struct ZoneEvaluator {
    zones: Vec<ZoneConfig>,
    rasters: Option<(u32, u32, Vec<ZoneMask>)>,
    /// When (media time) each track entered each zone, keyed by track id
    /// and zone index; absent while the track is outside.
    entered: HashMap<(u64, usize), Duration>,
}

impl ZoneEvaluator {
    #[must_use]
    pub fn new(zones: &[ZoneConfig]) -> Self {
        Self {
            zones: zones.to_vec(),
            rasters: None,
            entered: HashMap::new(),
        }
    }

    /// Whether the camera has zones. A camera without zones counts every
    /// confirmed object (adr/0038).
    #[must_use]
    pub fn has_zones(&self) -> bool {
        !self.zones.is_empty()
    }

    /// The names of the zones `track`, seen at `pts` in a `width` x `height`
    /// frame, counts in now. Call it for each frame the track is matched in.
    pub fn evaluate(
        &mut self,
        track: &Track,
        width: u32,
        height: u32,
        pts: Duration,
    ) -> Vec<String> {
        if self.zones.is_empty() || width == 0 || height == 0 {
            return Vec::new();
        }
        self.rasterize_for(width, height);
        let rasters = self
            .rasters
            .as_ref()
            .map_or(&[][..], |(_, _, r)| r.as_slice());
        let frame_area = f64::from(width) * f64::from(height);
        let area = f64::from(track.bbox.area()) / frame_area;
        let (x, y) = foot_pixel(track, width, height);
        let present: Vec<bool> = self
            .zones
            .iter()
            .zip(rasters)
            .map(|(zone, raster)| {
                zone.counts_label(&track.label)
                    && area >= f64::from(zone.min_area)
                    && raster.contains(x, y)
            })
            .collect();
        let mut counted = Vec::new();
        for (index, (zone, present)) in self.zones.iter().zip(present).enumerate() {
            let key = (track.id, index);
            if !present {
                self.entered.remove(&key);
                continue;
            }
            let since = *self.entered.entry(key).or_insert(pts);
            let stayed = pts.saturating_sub(since);
            if stayed.as_secs_f64() >= zone.loitering_seconds {
                counted.push(zone.name.clone());
            }
        }
        counted
    }

    /// Drop what is known about a track that was lost.
    pub fn forget(&mut self, track_id: u64) {
        self.entered.retain(|(id, _), _| *id != track_id);
    }

    /// Rebuild the rasters when the frame size changed.
    fn rasterize_for(&mut self, width: u32, height: u32) {
        let stale = !matches!(&self.rasters, Some((w, h, _)) if (*w, *h) == (width, height));
        if stale {
            let rasters = self
                .zones
                .iter()
                .map(|z| rasterize_polygon(&z.polygon, width, height))
                .collect();
            self.rasters = Some((width, height, rasters));
        }
    }
}

/// The pixel under the bottom centre of a track's box, clamped to the
/// frame: where the object stands.
fn foot_pixel(track: &Track, width: u32, height: u32) -> (u32, u32) {
    let b = &track.bbox;
    let x = f64::from((b.xmin + b.xmax) / 2.0);
    // `ymax` is the box's lower edge; the pixel above it is the last row
    // the object covers.
    let y = f64::from(b.ymax) - 0.5;
    let clamp = |v: f64, side: u32| -> u32 {
        // Truncation is the point: a coordinate names the pixel it is in.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let px = v.max(0.0).floor() as u32;
        px.min(side.saturating_sub(1))
    };
    (clamp(x, width), clamp(y, height))
}

#[cfg(test)]
mod tests;
