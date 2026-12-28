//! The admin commands that talk to a running server through its REST API
//! (adr/0077): `falcon login`, `falcon logout`,
//! `falcon cameras`, `falcon users` and `falcon export`.
//!
//! Every request goes through `falcon-client`, so a change to the API
//! reaches these commands as a compile error. Nothing here reads a server's
//! configuration file, opens its database or needs its master key: a
//! command runs from any machine that reaches the server, and is held to
//! the permissions of whoever is signed in.

// What a command did, prompts and warnings go to stderr where stdout is the
// answer itself.
#![allow(clippy::print_stderr)]

mod api;
mod args;
mod cameras;
mod coverage;
mod export;
mod session;
#[cfg(test)]
mod tests;
mod tls;
mod users;

use std::future::Future;

use eyre::Result;

pub use args::{
    CameraChangeArgs, CamerasArgs, CamerasCommand, DestinationArgs, ExportArgs, ExportCommand,
    LoginArgs, MotionSourceArg, RemoteArgs, TlsArgs, UsersArgs, UsersCommand,
};
pub use cameras::cameras;
pub use coverage::CoverageArgs;
pub use export::export;
pub use session::{login, logout, password};
pub use users::users;

/// Run one command to its end. One request at a time needs one thread.
fn block_on<T>(command: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(command)
}
