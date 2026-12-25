//! Each camera's decoder and the buffer it is filling.

use super::config::AudioStreamSpec;
use crate::error::CvError;
use crate::pcm::{AacPcmDecoder, AnalysisAccumulator, G711Law, MonoResampler};

/// Per-camera PCM chain state (decode → downmix → resample → accumulate,
/// cv/audio.md "Per-camera flow" step 1), built lazily from the first
/// frame's [`AudioStreamSpec`].
pub(super) enum PcmDecoder {
    Aac(AacPcmDecoder),
    G711(G711Law),
}

pub(super) struct CameraAudioState {
    pub(super) decoder: PcmDecoder,
    pub(super) resampler: MonoResampler,
    pub(super) accumulator: AnalysisAccumulator,
}

/// Outcome of a camera's PCM chain construction: a failed construction
/// (unsupported AAC configuration) disables analysis for that camera with
/// one WARN — it never fails the camera and never touches recording
/// (cv/audio.md D3).
pub(super) enum CameraSlot {
    /// Boxed: the PCM chain (decoder + resampler + accumulator) is large
    /// next to the unit `Disabled` variant, and the map holds one slot per
    /// camera for the process lifetime.
    Active(Box<CameraAudioState>),
    Disabled,
}

pub(super) fn build_camera_state(spec: &AudioStreamSpec) -> Result<CameraAudioState, CvError> {
    let (decoder, input_rate) = match spec {
        AudioStreamSpec::Aac {
            audio_specific_config,
        } => {
            let dec = AacPcmDecoder::new(audio_specific_config)?;
            let rate = dec.sample_rate();
            (PcmDecoder::Aac(dec), rate)
        }
        AudioStreamSpec::G711 { law } => (PcmDecoder::G711(*law), 8_000),
    };
    Ok(CameraAudioState {
        decoder,
        resampler: MonoResampler::new(input_rate)?,
        accumulator: AnalysisAccumulator::new(),
    })
}
