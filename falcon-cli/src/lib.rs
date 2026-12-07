//! Falcon operator CLI: the subcommands that work against cameras rather
//! than a running server, `falcon discover` (ONVIF WS-Discovery) and
//! `falcon camera doctor` (the camera-compatibility tester, adr/0048),
//! `falcon models fetch` (the pinned ONNX models, adr/0055), plus
//! the arguments of `falcon admin`, which `falcon-server` runs because it
//! owns the database edge. The `falcon` binary in `falcon-server`
//! dispatches to them (adr/0029-crate-topology.pkl, adr/0039).

// The subcommands' output is their product: they print reports to stdout.
#![allow(clippy::print_stdout)]

mod args;
pub mod discover;
pub mod doctor;
pub mod models;

pub use args::{
    AdminArgs, AdminCommand, CameraArgs, CameraCommand, CreateAccountArgs, DiscoverArgs,
    DoctorArgs, FetchArgs, ModelsArgs, ModelsCommand, RoleArg, TransportArg, VerifyArgs,
};
