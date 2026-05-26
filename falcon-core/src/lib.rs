//! Falcon shared foundations: errors, IDs, clocks, configuration, observability,
//! graceful shutdown, and the in-process event bus.
//!
//! Other crates in the workspace depend on `falcon-core` and nothing else from
//! this repo. Keep this crate small and free of integration concerns (no
//! database driver, no HTTP server, no ONNX runtime).

#![cfg_attr(docsrs, feature(doc_cfg))]
