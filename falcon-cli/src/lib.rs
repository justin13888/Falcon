//! Falcon operator CLI: the subcommands that work against cameras rather
//! than a running server, `falcon discover` (ONVIF WS-Discovery) and
//! `falcon camera-test` (the camera-compatibility probe), plus the arguments
//! of `falcon admin`, which `falcon-server` runs because it owns the
//! database edge. The `falcon` binary in `falcon-server` dispatches to them
//! (adr/0029-crate-topology.pkl, adr/0039).

// The subcommands' output is their product: they print reports to stdout.
#![allow(clippy::print_stdout)]

mod args;
pub mod camera_test;
pub mod discover;

pub use args::{
    AdminArgs, AdminCommand, CameraTestArgs, CreateAccountArgs, DiscoverArgs, RoleArg, TransportArg,
};
