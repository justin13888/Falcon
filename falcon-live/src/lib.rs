//! Falcon live: HLS over HTTP, of a camera's live streams from memory
//! (adr/0068) and of its recorded footage from storage, and clip export as
//! progressive MP4 (adr/0042).

mod cache;
mod error;
mod export;
mod hls;
mod live;
mod recorded;

#[cfg(test)]
mod test_helpers;

pub use cache::FragmentCache;
pub use error::LiveError;
pub use export::manifest;
pub use export::{
    Clip, ExportQueue, Exporter, FragmentError, FragmentSample, QueueLimits, fragment_samples,
};
pub use hls::{HlsAssembler, HlsRegistry};
pub use live::{LiveConfig, LiveFeed, LiveMuxer, LiveStream, Reload, StreamKind, live_stream};
pub use recorded::RecordedHls;
