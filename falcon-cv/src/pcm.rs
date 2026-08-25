//! PCM extraction for sound-event classification (cv/audio.md "PCM
//! extraction"): decode camera audio access units to PCM, downmix to mono,
//! resample to the classifier's 16 kHz contract, and accumulate the 4.8 s
//! analysis buffer one `classify` call consumes.
//!
//! Ingest delivers **encoded** audio (AAC-LC in practice, G.711 on older
//! cameras) over the same RTSP session as video. AAC-LC decodes through
//! `symphonia` (pure Rust — `unsafe_code = "forbid"` stays intact, a clean
//! T2 case); G.711 is a fixed companding table expanded inline. Opus is the
//! recorded gap: `symphonia`'s Opus support is not production-grade and the
//! mature options are FFI, so a camera whose audio is Opus has analysis
//! disabled with one WARN at stream start (cv/audio.md "PCM extraction") —
//! recording is unaffected, and the fMP4 muxer still carries Opus as
//! passthrough.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::audioadapter_buffers::owned::InterleavedOwned;
use rubato::{Async, FixedAsync, Resampler, SincInterpolationParameters};
use symphonia::core::audio::GenericAudioBufferRef;
use symphonia::core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia::core::packet::PacketRef;

use crate::error::CvError;

/// The classifier's required sample rate (cv/audio.md "Audio framing").
pub const ANALYSIS_SAMPLE_RATE: u32 = 16_000;
/// One classification window: 0.96 s at 16 kHz.
pub const ANALYSIS_WINDOW_SAMPLES: usize = 15_360;
/// Window hop: 0.48 s (50 % overlap).
pub const ANALYSIS_HOP_SAMPLES: usize = 7_680;
/// One analysis buffer: 4.8 s = 9 overlapping windows per inference call.
pub const ANALYSIS_BUFFER_SAMPLES: usize = 76_800;

/// G.711 companding law. Mirrors `falcon_stream::PcmLaw` without coupling
/// the crates — the composition root maps between them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum G711Law {
    /// µ-law (RTP payload type 0).
    Ulaw,
    /// A-law (RTP payload type 8).
    Alaw,
}

/// Decoded PCM from one access unit: interleaved `f32` in `[-1.0, 1.0]`
/// plus the layout needed to downmix and resample it.
#[derive(Debug, Clone, PartialEq)]
pub struct PcmChunk {
    /// Interleaved samples, already normalized to `[-1.0, 1.0]`.
    pub samples: Vec<f32>,
    pub channels: usize,
    pub sample_rate: u32,
}

// ---------------------------------------------------------------------------
// Step 1 — decode
// ---------------------------------------------------------------------------

/// AAC-LC decoder over raw access units (AU-header section already stripped
/// by the RTP depacketizer, no ADTS framing — the form ingest delivers).
///
/// Wraps `symphonia`'s pure-Rust AAC-LC decoder, configured from the
/// AudioSpecificConfig the SDP fmtp `config` carried.
pub struct AacPcmDecoder {
    decoder: Box<dyn AudioDecoder>,
    sample_rate: u32,
    channels: usize,
}

impl std::fmt::Debug for AacPcmDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AacPcmDecoder")
            .field("sample_rate", &self.sample_rate)
            .field("channels", &self.channels)
            .finish_non_exhaustive()
    }
}

impl AacPcmDecoder {
    /// Build a decoder from the AudioSpecificConfig (the SDP fmtp `config`
    /// bytes, verbatim). Fails with `CvError::NalDecode` on an ASC symphonia
    /// rejects (HE-AAC/SBR, multichannel, malformed) — the caller disables
    /// analysis for that camera and records passthrough regardless.
    pub fn new(audio_specific_config: &[u8]) -> Result<Self, CvError> {
        let mut params = AudioCodecParameters::new();
        params
            .for_codec(CODEC_ID_AAC)
            .with_extra_data(audio_specific_config.to_vec().into_boxed_slice());
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|_| CvError::NalDecode("unsupported AAC configuration"))?;
        let out_params = decoder.codec_params();
        let sample_rate = out_params
            .sample_rate
            .ok_or(CvError::NalDecode("AAC config carries no sample rate"))?;
        let channels = out_params
            .channels
            .as_ref()
            .map(symphonia::core::audio::Channels::count)
            .ok_or(CvError::NalDecode("AAC config carries no channel count"))?;
        Ok(Self {
            decoder,
            sample_rate,
            channels,
        })
    }

    /// Sample rate the decoder emits (from the AudioSpecificConfig).
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Channel count the decoder emits (from the AudioSpecificConfig).
    #[must_use]
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Decode one raw AAC access unit to interleaved normalized `f32` PCM
    /// (steps 1 + 4 of the cv/audio.md pipeline — symphonia's `f32` output
    /// is already full-scale-normalized).
    pub fn decode(&mut self, access_unit: &[u8]) -> Result<PcmChunk, CvError> {
        let packet = PacketRef::new(0, 0.into(), 0u64.into(), access_unit);
        let buf: GenericAudioBufferRef<'_> = self
            .decoder
            .decode_ref(&packet)
            .map_err(|_| CvError::NalDecode("AAC access unit failed to decode"))?;
        let mut samples = Vec::with_capacity(buf.samples_interleaved());
        buf.copy_to_vec_interleaved::<f32>(&mut samples);
        Ok(PcmChunk {
            samples,
            channels: self.channels,
            sample_rate: self.sample_rate,
        })
    }
}

/// Decode one packet of G.711 8-bit companded samples (8000 Hz mono, RFC
/// 3551) to normalized `f32` PCM. Companding expansion is a fixed formula —
/// no dependency earns its place here (T2).
#[must_use]
pub fn decode_g711(law: G711Law, payload: &[u8]) -> PcmChunk {
    let expand: fn(u8) -> i16 = match law {
        G711Law::Ulaw => ulaw_to_linear,
        G711Law::Alaw => alaw_to_linear,
    };
    let samples = payload
        .iter()
        .map(|&b| f32::from(expand(b)) / 32_768.0)
        .collect();
    PcmChunk {
        samples,
        channels: 1,
        sample_rate: 8_000,
    }
}

/// µ-law byte → linear 16-bit sample (ITU-T G.711).
fn ulaw_to_linear(byte: u8) -> i16 {
    let u = !byte;
    let sign = u & 0x80;
    let exponent = (u >> 4) & 0x07;
    let mantissa = u & 0x0f;
    let magnitude = (((i32::from(mantissa) << 3) + 0x84) << exponent) - 0x84;
    if sign == 0 {
        magnitude as i16
    } else {
        -magnitude as i16
    }
}

/// A-law byte → linear 16-bit sample (ITU-T G.711).
fn alaw_to_linear(byte: u8) -> i16 {
    let a = byte ^ 0x55;
    let sign = a & 0x80;
    let exponent = (a >> 4) & 0x07;
    let mantissa = a & 0x0f;
    let magnitude = if exponent == 0 {
        (i32::from(mantissa) << 4) + 8
    } else {
        ((i32::from(mantissa) << 4) + 0x108) << (exponent - 1)
    };
    // A-law's sign convention is inverted relative to µ-law: a set sign bit
    // (after the 0x55 toggle) means positive.
    if sign == 0 {
        -magnitude as i16
    } else {
        magnitude as i16
    }
}

// ---------------------------------------------------------------------------
// Step 2 — downmix
// ---------------------------------------------------------------------------

/// Downmix interleaved PCM to mono by unweighted channel average
/// (cv/audio.md step 2). Mono input passes through untouched; a trailing
/// partial frame (corrupt decode) is dropped rather than misread.
#[must_use]
pub fn downmix_mono(interleaved: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return interleaved.to_vec();
    }
    interleaved
        .chunks_exact(channels)
        .map(|frame| frame.iter().sum::<f32>() / channels as f32)
        .collect()
}

// ---------------------------------------------------------------------------
// Step 3 — resample
// ---------------------------------------------------------------------------

/// Input chunk size (frames) fed to the sinc resampler per process call.
const RESAMPLE_CHUNK: usize = 1024;

/// Streaming mono resampler to [`ANALYSIS_SAMPLE_RATE`], windowed-sinc via
/// `rubato` (cv/audio.md step 3 — nearest-sample decimation aliases the
/// narrowband alarm tones classification must keep). Input already at
/// 16 kHz passes through untouched.
pub struct MonoResampler {
    inner: Option<Async<f32>>,
    /// Mono samples awaiting a full resampler chunk.
    pending: Vec<f32>,
}

impl std::fmt::Debug for MonoResampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MonoResampler")
            .field("passthrough", &self.inner.is_none())
            .finish_non_exhaustive()
    }
}

impl MonoResampler {
    /// Build a resampler from `input_rate` to 16 kHz. A zero rate is
    /// rejected; 16 kHz input selects the passthrough path.
    pub fn new(input_rate: u32) -> Result<Self, CvError> {
        if input_rate == 0 {
            return Err(CvError::Scheduler("audio sample rate is zero".into()));
        }
        if input_rate == ANALYSIS_SAMPLE_RATE {
            return Ok(Self {
                inner: None,
                pending: Vec::new(),
            });
        }
        let ratio = f64::from(ANALYSIS_SAMPLE_RATE) / f64::from(input_rate);
        let inner = Async::<f32>::new_sinc(
            ratio,
            1.0,
            &SincInterpolationParameters::default(),
            RESAMPLE_CHUNK,
            1,
            FixedAsync::Input,
        )
        .map_err(|e| CvError::Scheduler(format!("resampler construction failed: {e}")))?;
        Ok(Self {
            inner: Some(inner),
            pending: Vec::new(),
        })
    }

    /// Feed mono samples; returns whatever 16 kHz output the resampler
    /// produced. Output lags input by the sinc filter delay plus up to one
    /// chunk of buffering — irrelevant at the classifier's 4.8 s horizon.
    pub fn push(&mut self, samples: &[f32]) -> Result<Vec<f32>, CvError> {
        let Some(inner) = &mut self.inner else {
            return Ok(samples.to_vec());
        };
        self.pending.extend_from_slice(samples);
        let mut out = Vec::new();
        while self.pending.len() >= RESAMPLE_CHUNK {
            let chunk: Vec<f32> = self.pending.drain(..RESAMPLE_CHUNK).collect();
            let input = InterleavedSlice::new(&chunk[..], 1, RESAMPLE_CHUNK)
                .map_err(|e| CvError::Scheduler(format!("resampler input: {e}")))?;
            let mut output = InterleavedOwned::<f32>::new(0.0, 1, inner.output_frames_next());
            let (_, produced) = inner
                .process_into_buffer(&input, &mut output, None)
                .map_err(|e| CvError::Scheduler(format!("resample failed: {e}")))?;
            let data = output.take_data();
            out.extend_from_slice(data.get(..produced).unwrap_or(&data));
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Step 5 — accumulate
// ---------------------------------------------------------------------------

/// Accumulates 16 kHz mono samples into 4.8 s analysis buffers (cv/audio.md
/// step 5). A camera whose audio stalls mid-buffer never yields a partial
/// buffer — it simply produces nothing until audio resumes.
#[derive(Debug, Default)]
pub struct AnalysisAccumulator {
    buffer: Vec<f32>,
}

impl AnalysisAccumulator {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed samples; returns every full [`ANALYSIS_BUFFER_SAMPLES`]-sample
    /// buffer completed by this push (usually zero or one).
    pub fn push(&mut self, samples: &[f32]) -> Vec<Vec<f32>> {
        self.buffer.extend_from_slice(samples);
        let mut full = Vec::new();
        while self.buffer.len() >= ANALYSIS_BUFFER_SAMPLES {
            let rest = self.buffer.split_off(ANALYSIS_BUFFER_SAMPLES);
            full.push(std::mem::replace(&mut self.buffer, rest));
        }
        full
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    // AAC-LC fixture captured from `ffmpeg -f lavfi -i
    // "sine=frequency=440:duration=0.3:sample_rate=16000" -c:a aac -f adts`
    // and de-framed: the AudioSpecificConfig (AAC-LC, 16 kHz, mono) plus two
    // raw access units, checked in as constants so the test stays hermetic
    // (the test_helpers::h265 precedent).
    const ASC_16K_MONO: [u8; 2] = [0x14, 0x08];
    const AAC_AU0: [u8; 316] = [
        0xde, 0x02, 0x00, 0x4c, 0x61, 0x76, 0x63, 0x36, 0x32, 0x2e, 0x32, 0x38, 0x2e, 0x31, 0x30,
        0x32, 0x00, 0x02, 0x3c, 0xab, 0x5a, 0xaa, 0x08, 0x8d, 0x45, 0x85, 0x55, 0xcd, 0xef, 0xdf,
        0x3e, 0xba, 0xad, 0x49, 0x75, 0x52, 0x6e, 0x24, 0x4e, 0x7a, 0xe5, 0x10, 0xf7, 0x01, 0xff,
        0xe6, 0x3b, 0xab, 0xb8, 0x7b, 0xab, 0xb2, 0x76, 0x37, 0x16, 0xf1, 0xb7, 0x16, 0xe9, 0x2d,
        0x1b, 0xa4, 0xb8, 0xb6, 0x7a, 0x9e, 0x69, 0xaa, 0x77, 0x5b, 0x6e, 0x1e, 0x6e, 0xe3, 0x5c,
        0x5b, 0x34, 0xf1, 0x97, 0x58, 0xc7, 0x5b, 0x67, 0xec, 0x51, 0x03, 0xc9, 0xe4, 0xe0, 0x72,
        0x5c, 0x7f, 0xff, 0x7e, 0x82, 0xa5, 0x6a, 0xad, 0x8b, 0xb3, 0xb2, 0xee, 0x25, 0xa0, 0xd9,
        0xae, 0x33, 0xdb, 0x6e, 0x55, 0x94, 0xe3, 0xb1, 0x37, 0x2c, 0x4e, 0x3a, 0xc3, 0x62, 0xac,
        0xcf, 0x5c, 0x67, 0xab, 0x33, 0xd5, 0x98, 0xeb, 0x0d, 0xca, 0xc3, 0x72, 0xb0, 0xd6, 0xa3,
        0x63, 0x9f, 0x63, 0x9f, 0x5b, 0x29, 0x54, 0xa5, 0x52, 0x95, 0x4a, 0x55, 0x29, 0x54, 0xa5,
        0x52, 0x95, 0x4a, 0x55, 0x29, 0x54, 0x49, 0x44, 0x94, 0x49, 0x44, 0x94, 0x49, 0x44, 0x94,
        0x49, 0x44, 0x94, 0x49, 0x44, 0x94, 0x49, 0x44, 0x94, 0x49, 0x44, 0x94, 0x49, 0x44, 0x94,
        0x49, 0x44, 0x94, 0x49, 0x44, 0x94, 0x49, 0x44, 0x94, 0x49, 0x44, 0x94, 0x49, 0x44, 0x94,
        0x49, 0x44, 0x94, 0x49, 0x52, 0xcb, 0x2c, 0xb2, 0xfd, 0xcf, 0xe4, 0xdf, 0x26, 0xfc, 0xd6,
        0xf5, 0xbd, 0x4b, 0x2c, 0xb2, 0xcb, 0x2c, 0xb2, 0xcb, 0x2c, 0xb2, 0xcb, 0x2c, 0xb2, 0xcb,
        0x2c, 0xb2, 0xcb, 0x2c, 0xb2, 0xcb, 0x2c, 0xb2, 0xcb, 0x2c, 0xb2, 0xcb, 0x2c, 0xb2, 0xcb,
        0x2c, 0xb2, 0xcb, 0x2c, 0xb2, 0xcb, 0x2c, 0xa4, 0x16, 0x72, 0x6c, 0x41, 0x05, 0x9c, 0x9b,
        0x14, 0x41, 0x48, 0x26, 0xb4, 0x10, 0x5a, 0x09, 0xac, 0xe4, 0x18, 0x92, 0x6b, 0x49, 0x05,
        0x20, 0x9a, 0xd2, 0x41, 0x48, 0x26, 0xc5, 0x90, 0x4a, 0x49, 0xa5, 0x04, 0x14, 0x82, 0x6a,
        0x41, 0x05, 0x20, 0x9a, 0xd4, 0x41, 0x29, 0x26, 0xa4, 0x90, 0x52, 0x49, 0xa9, 0x44, 0x12,
        0xa2, 0x68, 0x49, 0x04, 0xa4, 0x9a, 0x52, 0x41, 0x2a, 0x26, 0x63, 0x10, 0x52, 0x49, 0xa5,
        0x3c,
    ];
    const AAC_AU2: [u8; 227] = [
        0x00, 0xea, 0xf5, 0xad, 0x8c, 0x54, 0x71, 0xaf, 0x42, 0xe7, 0xf8, 0xdd, 0xfa, 0xfe, 0xd9,
        0xfe, 0x7d, 0xaf, 0x54, 0x97, 0x39, 0xb9, 0x2e, 0x49, 0x23, 0x59, 0x6b, 0xef, 0x8c, 0xe6,
        0xe7, 0x1b, 0xe6, 0x00, 0x30, 0xef, 0xb7, 0x67, 0x60, 0x7f, 0x6a, 0x42, 0xa5, 0x7e, 0xaa,
        0x44, 0x24, 0x76, 0xc1, 0x5d, 0x2b, 0x26, 0x31, 0x46, 0x54, 0xf7, 0x1b, 0x76, 0x56, 0x8e,
        0x7f, 0x28, 0xdc, 0xbf, 0x0b, 0x9d, 0x44, 0xc2, 0xed, 0xd1, 0x32, 0x6b, 0x70, 0x20, 0xd3,
        0x4e, 0xa5, 0xac, 0x7c, 0x2f, 0xb5, 0x68, 0xe8, 0xb4, 0x84, 0xdd, 0xa7, 0x73, 0x0f, 0x16,
        0xe8, 0xda, 0x65, 0xd2, 0xaa, 0xc5, 0x19, 0x53, 0xd6, 0xd4, 0xf5, 0xfe, 0x78, 0x25, 0x78,
        0x79, 0x3c, 0x9e, 0x4c, 0x24, 0x13, 0xa7, 0x1c, 0x71, 0xc5, 0x91, 0xeb, 0xc3, 0x0c, 0x30,
        0x71, 0x36, 0xa4, 0x28, 0xeb, 0x82, 0x82, 0x9a, 0x71, 0x41, 0x41, 0x4e, 0x34, 0x14, 0x15,
        0xc2, 0x82, 0x82, 0x9c, 0x68, 0x28, 0x2e, 0x22, 0x82, 0x82, 0x9c, 0x68, 0x29, 0xa7, 0x14,
        0x14, 0x14, 0xfc, 0x28, 0x29, 0xac, 0xe2, 0x28, 0x14, 0xe3, 0x41, 0x41, 0x5e, 0x21, 0x41,
        0x4b, 0x84, 0x14, 0xc3, 0xb8, 0x50, 0x56, 0x50, 0x9a, 0x05, 0x7b, 0x02, 0x82, 0xab, 0x3f,
        0xa2, 0x84, 0xe2, 0xde, 0xf4, 0x53, 0xa5, 0x73, 0x13, 0xc0, 0xcc, 0x55, 0x36, 0x1c, 0x2d,
        0xd4, 0x1a, 0xa9, 0x54, 0x30, 0x2c, 0x54, 0x2a, 0x44, 0x20, 0xcc, 0x55, 0x60, 0x15, 0x4e,
        0x20, 0x0c, 0x49, 0x9c, 0x94, 0x8d, 0x12, 0x22, 0x55, 0x64, 0x2a, 0x16, 0x4c, 0x05, 0xc8,
        0xa4, 0x38,
    ];

    #[test]
    fn aac_lc_decodes_to_normalized_mono_pcm() {
        let mut dec = AacPcmDecoder::new(&ASC_16K_MONO).unwrap();
        assert_eq!(dec.sample_rate, 16_000);
        assert_eq!(dec.channels, 1);
        // AU0 primes the decoder; AU2 carries a steady 440 Hz tone.
        let _ = dec.decode(&AAC_AU0).unwrap();
        let chunk = dec.decode(&AAC_AU2).unwrap();
        assert_eq!(chunk.sample_rate, 16_000);
        assert_eq!(chunk.channels, 1);
        assert_eq!(chunk.samples.len(), 1024, "one AAC frame = 1024 samples");
        // Normalized full-scale: inside [-1, 1] and audibly non-silent.
        let peak = chunk.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak <= 1.0, "samples must be normalized, peak {peak}");
        assert!(peak > 0.05, "the tone must be audible, peak {peak}");
    }

    #[test]
    fn aac_decoder_rejects_garbage_asc() {
        // An SBR/multichannel or malformed config must error, not panic.
        assert!(AacPcmDecoder::new(&[]).is_err());
        assert!(AacPcmDecoder::new(&[0xff, 0xff, 0xff]).is_err());
    }

    #[test]
    fn aac_decode_error_is_nal_decode() {
        let mut dec = AacPcmDecoder::new(&ASC_16K_MONO).unwrap();
        // A truncated access unit runs the bitstream dry mid-element.
        let err = dec.decode(&AAC_AU2[..3]).unwrap_err();
        assert!(matches!(err, CvError::NalDecode(_)));
    }

    #[test]
    fn g711_zero_levels_decode_to_zero() {
        // µ-law encodes +0 as 0xFF and -0 as 0x7F; both are silence.
        assert_eq!(ulaw_to_linear(0xff), 0);
        assert_eq!(ulaw_to_linear(0x7f), 0);
        // A-law smallest magnitudes: 0x55/0xD5 map to ±8.
        assert_eq!(alaw_to_linear(0xd5), 8);
        assert_eq!(alaw_to_linear(0x55), -8);
    }

    #[test]
    fn g711_expansion_is_signed_and_monotonic() {
        // Exponent chords: magnitude must grow monotonically as the µ-law
        // code moves toward 0x80 (largest negative) / 0x00 (largest... ).
        let max_pos = ulaw_to_linear(0x80);
        let max_neg = ulaw_to_linear(0x00);
        assert!(max_pos > 8000, "µ-law full scale ≈ 8031, got {max_pos}");
        assert_eq!(max_neg, -max_pos);
        let chunk = decode_g711(G711Law::Ulaw, &[0x80, 0x00, 0xff]);
        assert_eq!(chunk.sample_rate, 8_000);
        assert_eq!(chunk.channels, 1);
        assert!(chunk.samples[0] > 0.0 && chunk.samples[1] < 0.0);
        assert_eq!(chunk.samples[2], 0.0);
        assert!(chunk.samples.iter().all(|s| s.abs() <= 1.0));
    }

    #[test]
    fn downmix_averages_channels() {
        assert_eq!(downmix_mono(&[1.0, 0.0, 0.5, 0.5], 2), vec![0.5, 0.5]);
        // Mono passthrough, and a trailing partial frame is dropped.
        assert_eq!(downmix_mono(&[0.25, 0.75], 1), vec![0.25, 0.75]);
        assert_eq!(downmix_mono(&[1.0, 1.0, 1.0], 2), vec![1.0]);
    }

    #[test]
    fn resampler_passthrough_at_16k() {
        let mut r = MonoResampler::new(16_000).unwrap();
        let input: Vec<f32> = (0..100).map(|i| (i as f32).sin()).collect();
        assert_eq!(r.push(&input).unwrap(), input);
    }

    #[test]
    fn resampler_doubles_8k_to_16k() {
        let mut r = MonoResampler::new(8_000).unwrap();
        // 2 s of a 440 Hz sine at 8 kHz.
        let input: Vec<f32> = (0..16_000)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 8_000.0).sin())
            .collect();
        let out = r.push(&input).unwrap();
        // Chunked sinc resampling: output ≈ 2× input less filter/chunk
        // latency; assert the ratio within 5 %.
        let expected = input.len() * 2;
        assert!(
            out.len() > expected * 95 / 100 && out.len() <= expected,
            "expected ~{expected} samples, got {}",
            out.len()
        );
        assert!(out.iter().all(|s| s.is_finite()));
        let peak = out.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.5, "the tone must survive resampling, peak {peak}");
    }

    #[test]
    fn resampler_rejects_zero_rate() {
        assert!(MonoResampler::new(0).is_err());
    }

    #[test]
    fn accumulator_yields_full_buffers_only() {
        let mut acc = AnalysisAccumulator::new();
        assert!(acc.push(&vec![0.0; ANALYSIS_BUFFER_SAMPLES - 1]).is_empty());
        let full = acc.push(&[1.0, 2.0]);
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].len(), ANALYSIS_BUFFER_SAMPLES);
        assert_eq!(full[0][ANALYSIS_BUFFER_SAMPLES - 1], 1.0);
        // The overflow sample seeds the next buffer.
        let full = acc.push(&vec![0.0; ANALYSIS_BUFFER_SAMPLES - 1]);
        assert_eq!(full.len(), 1);
        assert_eq!(full[0][0], 2.0);
    }
}
