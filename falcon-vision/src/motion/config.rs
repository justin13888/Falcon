//! What the luma gate is told: which codecs decode, and its thresholds.

use std::time::Duration;

use falcon_media::VideoCodec;

/// Which stream codecs the process's selected CV decode backend can turn
/// into pixels for analysis, plus the backend's name for diagnostics.
/// Populated by the composition root from `KeyframeDecoder::supports`
/// (cv/pipeline.md "Codec capability", D7) and handed to each
/// [`LumaDeltaGate`](super::LumaDeltaGate); the gate itself never touches the decoder. A camera
/// whose stream codec is absent from `codecs` can never receive an analysis
/// verdict, so the gate fails open on the first frame instead of waiting out
/// the starvation latch ([stream/recording] D11).
#[derive(Debug, Clone)]
pub struct AnalysisCapability {
    /// The decode backend's `name()` (`"openh264"`).
    pub backend: String,
    /// The codecs that backend can decode.
    pub codecs: Vec<VideoCodec>,
}

impl AnalysisCapability {
    /// Whether the analysis backend can decode `codec` at all.
    #[must_use]
    pub fn supports(&self, codec: VideoCodec) -> bool {
        self.codecs.contains(&codec)
    }
}

/// Per-camera thresholds for [`LumaDeltaGate`](super::LumaDeltaGate), populated from the
/// `cameras.<label>.motion_*` config keys ([configuration](../../docs/configuration.md)).
#[derive(Debug, Clone)]
pub struct LumaDeltaConfig {
    /// Fraction of the (zone's) analysis pixels that must change before the
    /// zone fires (`motion_sensitivity`). With zones configured this is the
    /// inherited default a zone without its own `sensitivity` resolves to at
    /// wiring time; with no zones it is the implicit whole-frame zone's
    /// sensitivity.
    pub sensitivity: f32,
    /// Per-pixel absolute luma delta (of 0..255) counted as changed
    /// (`motion_luma_threshold`); below it is sensor noise.
    pub luma_threshold: u8,
    /// Media time (PTS delta, never wall clock — recording.md D2) that must
    /// pass with no confirmed trigger before `Active` releases to `Idle`
    /// (`motion_cooldown_seconds`).
    pub cooldown: Duration,
    /// Named polygon zones (`cameras.<label>.zones`,
    /// [stream/recording] "Per-camera polygon zones"), sensitivities already
    /// resolved. Empty = one implicit zone covering the whole frame at
    /// [`Self::sensitivity`], reported under the `zone="frame"` metric
    /// label.
    pub zones: Vec<MotionZone>,
}

impl Default for LumaDeltaConfig {
    fn default() -> Self {
        Self {
            sensitivity: 0.02,
            luma_threshold: 12,
            cooldown: Duration::from_secs(10),
            zones: Vec::new(),
        }
    }
}

/// One named motion zone with its sensitivity resolved (a config zone
/// without an explicit `sensitivity` inherits the camera's
/// `motion_sensitivity` before it gets here). The polygon is kept in
/// normalized coordinates so masks can be rebuilt if the analysis
/// dimensions change (a source smaller than the analysis buffer, or a
/// resolution rollover); rasterization otherwise happens once, at gate
/// construction — never per frame.
#[derive(Debug, Clone)]
pub struct MotionZone {
    /// Zone label — the `zone` label on `falcon_motion_changed_fraction`.
    pub name: String,
    /// Fraction of the zone's pixels that must change for the zone to fire.
    pub sensitivity: f32,
    /// Polygon in normalized `[0, 1]` frame coordinates, origin top-left.
    pub polygon: Vec<[f64; 2]>,
}
