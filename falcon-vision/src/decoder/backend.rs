//! Decode-backend selection (cv/pipeline.md D6, server/wiring.md step 7a).
//!
//! [`select_decode_backend`] is the one place `decode.backend` is resolved
//! into a concrete production [`KeyframeDecoder`]. It runs **once at
//! startup**, called by the composition root, never per keyframe; the
//! outcome is fixed for the process lifetime (cv/pipeline.md A5). The
//! function is pure over an injected [`NvdecProbe`], so the full selection
//! matrix (`auto`/`nvdec`/`cpu` × probe ok/fail) is unit-testable without a
//! GPU.

use std::sync::Arc;

use falcon_core::DecodeBackend;

use super::nvdec::{NvdecDecoder, NvdecProbe, NvdecProbeError};
use super::{KeyframeDecoder, OpenH264Decoder, TimedDecoder};

/// Every known `backend` label value of `falcon_cv_decode_backend_active`
/// (core/observability.md catalog). The gauge is emitted for **all** of
/// these at startup — `1` for the selected backend, `0` for the rest — so
/// an absent series can never be confused with an unselected backend.
pub const DECODE_BACKEND_LABELS: [&str; 2] = ["nvdec", "openh264"];

/// Outcome of startup decode-backend selection.
pub struct DecodeBackendSelection {
    /// The production decoder, already wrapped in [`TimedDecoder`] so
    /// `falcon_cv_decode_seconds{backend}` is recorded on every call.
    pub decoder: Arc<dyn KeyframeDecoder>,
    /// The selected backend's metric/label name (`"nvdec"` / `"openh264"`).
    pub backend: &'static str,
    /// `Some(reason)` iff `decode.backend = "auto"` probed NVDEC and fell
    /// back to the CPU backend. The composition root must surface it loudly:
    /// startup `WARN` + `cv:decode` degradation (cv/pipeline.md
    /// "Observability of backend state").
    pub fallback_reason: Option<String>,
}

impl std::fmt::Debug for DecodeBackendSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodeBackendSelection")
            .field("backend", &self.backend)
            .field("fallback_reason", &self.fallback_reason)
            .finish_non_exhaustive()
    }
}

/// Selection failure. Only `decode.backend = "nvdec"` can fail: an explicit
/// NVDEC request with no usable device is a **startup abort**, never a
/// silent fallback (cv/pipeline.md D6, philosophy T4).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeBackendError {
    #[error(
        "decode.backend = \"nvdec\" but NVDEC is unavailable: {probe}. An explicit NVDEC \
         request never falls back silently; fix the GPU/driver stack (operations/deployment.md, \
         operations/host-setup.md) or set decode.backend = \"auto\" or \"cpu\""
    )]
    NvdecUnavailable { probe: NvdecProbeError },
}

/// Resolve `decode.backend` into the production decoder, per the pinned
/// behaviour table (cv/pipeline.md "Backend selection"):
///
/// | requested | probe ok | probe failed |
/// |---|---|---|
/// | `auto` | NVDEC | CPU + `fallback_reason` (loud) |
/// | `nvdec` | NVDEC | `Err` — startup abort |
/// | `cpu` | *(no probe run)* CPU | — |
///
/// Also emits `falcon_cv_decode_backend_active` for every known backend —
/// the set-once-at-startup gauge the observability catalog pins.
pub fn select_decode_backend(
    requested: DecodeBackend,
    probe: &dyn NvdecProbe,
) -> Result<DecodeBackendSelection, DecodeBackendError> {
    let selection = match requested {
        DecodeBackend::Cpu => cpu_selection(None),
        DecodeBackend::Nvdec => match probe.probe() {
            Ok(engine) => nvdec_selection(&engine),
            Err(probe) => return Err(DecodeBackendError::NvdecUnavailable { probe }),
        },
        DecodeBackend::Auto => match probe.probe() {
            Ok(engine) => nvdec_selection(&engine),
            Err(e) => cpu_selection(Some(e.to_string())),
        },
    };
    record_backend_active(selection.backend);
    Ok(selection)
}

fn cpu_selection(fallback_reason: Option<String>) -> DecodeBackendSelection {
    DecodeBackendSelection {
        decoder: Arc::new(TimedDecoder::new(Arc::new(OpenH264Decoder::new()))),
        backend: "openh264",
        fallback_reason,
    }
}

fn nvdec_selection(engine: &Arc<dyn super::nvdec::NvdecEngine>) -> DecodeBackendSelection {
    DecodeBackendSelection {
        decoder: Arc::new(TimedDecoder::new(Arc::new(NvdecDecoder::new(
            engine.clone(),
        )))),
        backend: "nvdec",
        fallback_reason: None,
    }
}

/// Set `falcon_cv_decode_backend_active{backend}` to `1` for the selected
/// backend and `0` for every other known value — once, at startup
/// (core/observability.md catalog; cv/pipeline.md "Observability of backend
/// state"). An operator alerts on
/// `falcon_cv_decode_backend_active{backend="openh264"} == 1` where GPU
/// decode was expected.
pub fn record_backend_active(selected: &str) {
    for label in DECODE_BACKEND_LABELS {
        let value = if label == selected { 1.0 } else { 0.0 };
        metrics::gauge!("falcon_cv_decode_backend_active", "backend" => label).set(value);
    }
}
