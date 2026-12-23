//! Falcon live: the per-camera HLS / LL-HLS assembler and its registry,
//! serving live edges and recorded playback over HTTP
//! (adr/0029-crate-topology.pkl), and clip export as progressive MP4
//! (adr/0042).

mod error;
mod export;
mod hls;

#[cfg(test)]
mod test_helpers;

pub use error::LiveError;
pub use export::{
    Clip, ExportQueue, Exporter, FragmentError, FragmentSample, QueueLimits, fragment_samples,
};
pub use hls::{HlsAssembler, HlsRegistry, WindowEntry};
