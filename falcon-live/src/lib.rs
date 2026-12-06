//! Falcon live: the per-camera HLS / LL-HLS assembler and its registry,
//! serving live edges and recorded playback over HTTP
//! (adr/0029-crate-topology.pkl).

mod error;
mod export;
mod hls;

#[cfg(test)]
mod test_helpers;

pub use error::LiveError;
pub use hls::{HlsAssembler, HlsRegistry, WindowEntry};
