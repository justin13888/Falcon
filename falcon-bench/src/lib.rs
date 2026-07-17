//! Falcon benchmark suite ([operations/benchmarks](../../docs/operations/benchmarks.md)).
//!
//! This crate carries no production code: `benches/` holds the criterion
//! micro-benchmarks over the hot paths (muxing, encryption, HLS assembly,
//! event-bus fan-out), and the e2e harness binary (S39) drives the compiled
//! release `falcon` binary as a child process. Nothing in the workspace
//! depends on this crate.
