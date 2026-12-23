//! Typed client for the Falcon REST API (adr/0002).
//!
//! Every item is generated at build time by spargen from the committed
//! `falcon-api/openapi.json`; nothing here is written by hand. A route,
//! parameter or schema change in the server therefore reaches each consumer
//! (the CLI, the end-to-end tests, the camera doctor) as a compile error.
//!
//! HLS playlists are the exception: every path ending in `.m3u8` is left out
//! of the client (adr/0057), so a change to one raises no compile error. Read
//! a playlist by requesting its URL.
//!
//! ```no_run
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let client = falcon_client::Client::new("http://127.0.0.1:8080")?;
//! let build = client.version().await?.into_inner();
//! # let _ = build;
//! # Ok(())
//! # }
//! ```

// Generated code is not this workspace's to style: the runtime's internal
// state machines (`Next`, `LinkPaginator`, `EventStream`) hold trait objects
// with no useful `Debug`, and its RFC 3339 codec slices after checking
// lengths. Correctness lints stay on.
#[allow(
    missing_debug_implementations,
    clippy::indexing_slicing,
    clippy::collapsible_if
)]
mod generated {
    include!(concat!(env!("OUT_DIR"), "/falcon_api.rs"));
}

pub use generated::*;
