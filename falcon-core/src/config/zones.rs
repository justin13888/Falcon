//! A camera's zones and privacy masks, and the polygons both are drawn with.

use serde::{Deserialize, Serialize};
use validator::ValidationError;

/// One named zone: a polygon in normalized `[0, 1]` frame coordinates
/// (origin top-left, resolution-independent) with an optional per-zone
/// motion sensitivity override ([stream/recording] "Per-camera polygon
/// zones", [configuration](../../docs/configuration.md)
/// `cameras.<label>.zones`), and the object filters that decide which
/// tracked objects in it make a review item an alert (adr/0038).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZoneConfig {
    /// Zone label, used in logs and the `zone` metric label; non-empty and
    /// unique within the camera.
    pub name: String,
    /// At least 3 vertices, every coordinate in `[0.0, 1.0]`.
    pub polygon: Vec<[f64; 2]>,
    /// Per-zone override of the firing fraction, in `(0.0, 1.0]`; inherits
    /// the camera's `motion_sensitivity` when absent.
    pub sensitivity: Option<f32>,
    /// Object labels the zone counts (`person`, `car`, ...). Empty, the
    /// default, counts every label.
    #[serde(default)]
    pub objects: Vec<String>,
    /// The smallest object the zone counts, as a fraction of the frame's
    /// area in `[0.0, 1.0)`. `0`, the default, counts any size.
    #[serde(default)]
    pub min_area: f32,
    /// Seconds an object must stay in the zone before it counts, in
    /// `[0, 86400]`. `0`, the default, counts it on entry.
    #[serde(default)]
    pub loitering_seconds: f64,
}

impl ZoneConfig {
    /// Whether the zone counts objects labelled `label`.
    #[must_use]
    pub fn counts_label(&self, label: &str) -> bool {
        self.objects.is_empty() || self.objects.iter().any(|o| o == label)
    }
}

/// One named analysis mask: a polygon in normalized `[0, 1]` frame
/// coordinates whose pixels analysis never sees (adr/0038).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaskConfig {
    /// Non-empty and unique within the camera.
    pub name: String,
    /// At least 3 vertices, every coordinate in `[0.0, 1.0]`.
    pub polygon: Vec<[f64; 2]>,
}

/// Load-time motion-zone validation ([stream/recording] "Per-camera polygon
/// zones", [configuration](../../docs/configuration.md)
/// `cameras.<label>.zones`): names non-empty and
/// unique, polygons non-degenerate with in-range coordinates, sensitivities
/// in `(0.0, 1.0]`, and — the rasterization rule — every polygon must cover
/// at least one pixel at the analysis resolution. A zone that can never fire
/// means a camera that never records, so an empty mask is a load error, not
/// a silently dead zone. The offending camera key is prepended by
/// [`FalconConfig::load`](super::FalconConfig::load)'s per-camera wrapper.
///
/// Public because the GraphQL zone mutations (api/graphql.md) apply exactly
/// this validation — same rules, same pinned messages — to zones arriving
/// over the wire before persisting them.
pub fn validate_camera_zones(zones: &[ZoneConfig]) -> Result<(), ValidationError> {
    let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for zone in zones {
        validate_named_polygon(PolygonKind::Zone, &zone.name, &zone.polygon, &mut seen)?;
        let invalid = |code: &'static str, what: &str| {
            Err(ValidationError::new(code)
                .with_message(format!("zone \"{}\": {what}", zone.name).into()))
        };
        if zone.sensitivity.is_some_and(|s| !(s > 0.0 && s <= 1.0)) {
            return invalid(
                "zone_sensitivity_out_of_range",
                "sensitivity must be in (0.0, 1.0]",
            );
        }
        if zone.objects.iter().any(String::is_empty) {
            return invalid("zone_object_empty", "object labels must be non-empty");
        }
        if !(0.0..1.0).contains(&zone.min_area) {
            return invalid(
                "zone_min_area_out_of_range",
                "min_area must be in [0.0, 1.0)",
            );
        }
        if !(0.0..=MAX_LOITERING_SECONDS).contains(&zone.loitering_seconds) {
            return invalid(
                "zone_loitering_out_of_range",
                "loitering_seconds must be in [0, 86400]",
            );
        }
    }
    Ok(())
}

/// The longest loitering time a zone may ask for: one day.
const MAX_LOITERING_SECONDS: f64 = 86_400.0;

/// Load-time analysis-mask validation (adr/0038): the same polygon rules
/// zones follow, so a mask that covers no pixel at the analysis resolution
/// is an error, not a silently inert mask.
///
/// Public because the REST mask operations apply exactly this validation
/// before persisting a camera's masks.
pub fn validate_camera_masks(masks: &[MaskConfig]) -> Result<(), ValidationError> {
    let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for mask in masks {
        validate_named_polygon(PolygonKind::Mask, &mask.name, &mask.polygon, &mut seen)?;
    }
    Ok(())
}

/// What a validated polygon is, which picks its error codes and wording.
#[derive(Clone, Copy)]
enum PolygonKind {
    Zone,
    Mask,
}

impl PolygonKind {
    fn noun(self) -> &'static str {
        match self {
            Self::Zone => "zone",
            Self::Mask => "mask",
        }
    }

    /// The error codes for an empty name, a duplicate name, too few
    /// vertices, an out-of-range coordinate and an empty raster, in order.
    fn codes(self) -> [&'static str; 5] {
        match self {
            Self::Zone => [
                "zone_name_empty",
                "zone_name_duplicate",
                "zone_polygon_degenerate",
                "zone_polygon_out_of_range",
                "zone_mask_empty",
            ],
            Self::Mask => [
                "mask_name_empty",
                "mask_name_duplicate",
                "mask_polygon_degenerate",
                "mask_polygon_out_of_range",
                "mask_raster_empty",
            ],
        }
    }
}

/// The rules every named polygon follows: a non-empty name unique among its
/// kind, at least three vertices, every coordinate in `[0, 1]`, and at least
/// one pixel covered at the analysis resolution.
fn validate_named_polygon<'a>(
    kind: PolygonKind,
    name: &'a str,
    polygon: &[[f64; 2]],
    seen: &mut std::collections::BTreeSet<&'a str>,
) -> Result<(), ValidationError> {
    let noun = kind.noun();
    let [empty, duplicate, degenerate, out_of_range, raster_empty] = kind.codes();
    if name.is_empty() {
        return Err(ValidationError::new(empty)
            .with_message(format!("{noun} name must be non-empty").into()));
    }
    let invalid = |code: &'static str, what: String| {
        Err(ValidationError::new(code).with_message(format!("{noun} \"{name}\": {what}").into()))
    };
    if !seen.insert(name) {
        return invalid(
            duplicate,
            format!("duplicate {noun} name within the camera"),
        );
    }
    if polygon.len() < 3 {
        return invalid(degenerate, "polygon must have at least 3 vertices".into());
    }
    if polygon.iter().flatten().any(|c| !(0.0..=1.0).contains(c)) {
        return invalid(
            out_of_range,
            "polygon coordinates must be within [0.0, 1.0]".into(),
        );
    }
    let raster = crate::zones::rasterize_polygon(
        polygon,
        crate::zones::ZONE_ANALYSIS_WIDTH,
        crate::zones::ZONE_ANALYSIS_HEIGHT,
    );
    if raster.is_empty() {
        let consequence = match kind {
            PolygonKind::Zone => "the zone could never fire",
            PolygonKind::Mask => "the mask would hide nothing",
        };
        return invalid(
            raster_empty,
            format!(
                "polygon rasterizes to an empty mask at the {}x{} analysis resolution — {consequence}",
                crate::zones::ZONE_ANALYSIS_WIDTH,
                crate::zones::ZONE_ANALYSIS_HEIGHT,
            ),
        );
    }
    Ok(())
}
