//! Command-line interface for the `falcon` binary.

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use falcon_cli::remote::{CamerasArgs, ExportArgs, LoginArgs, UsersArgs};
use falcon_cli::{AdminArgs, CameraArgs, DiscoverArgs, ModelsArgs};

use crate::backup::BackupCommand;
use crate::keys::KeysCommand;
use crate::store::StoreCommand;

#[derive(Debug, Parser)]
#[command(
    name = "falcon",
    version,
    about = "Falcon surveillance system",
    long_about = None,
)]
pub(crate) struct Cli {
    /// Path to a TOML configuration file. If omitted, the server starts with
    /// defaults overlaid by `FALCON_*` environment variables.
    #[arg(long, short, global = true, env = "FALCON_CONFIG")]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
// `Camera` carries a full flag struct while the unit variants carry
// nothing; the enum is parsed exactly once per process, and boxing the
// variant fights clap's derive for no runtime benefit.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Command {
    /// Start the HTTP API and HLS server.
    Serve,
    /// Apply any pending database migrations and exit.
    Migrate,
    /// Validate the configuration file and exit. Useful in CI.
    ConfigValidate,
    /// Manage what lives in the database rather than the configuration
    /// file (adr/0046).
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Print a base64-encoded random 32-byte master key to stdout. Use this
    /// to bootstrap the at-rest encryption key, or to make the new key of a
    /// `falcon keys rotate`.
    GenerateKey,
    /// Manage the data keys sealed under the master key (adr/0051):
    /// `falcon keys rotate --old-key-file PATH` re-wraps them under the
    /// master key the configuration names, rewriting no footage.
    #[command(subcommand)]
    Keys(KeysCommand),
    /// Show and settle which storage backends belong to this database
    /// (adr/0061). Falcon refuses to write to or delete from a store whose
    /// marker disagrees with the database: `falcon store status` says why,
    /// `falcon store adopt` takes a store over with its footage, and
    /// `falcon store init` begins an empty one in place of a lost one.
    #[command(subcommand)]
    Store(StoreCommand),
    /// Check and use the off-site replicas (adr/0063): `falcon backup
    /// verify` compares each with the database, and `falcon backup restore`
    /// rebuilds a lost server from one.
    #[command(subcommand)]
    Backup(BackupCommand),
    /// Probe the server's own liveness endpoint (`/livez` on the ops
    /// listener) and exit `0` when it answers 200, nonzero otherwise. Written
    /// for exec-form container `HEALTHCHECK` invocation: the distroless image
    /// has no shell and no curl, so the binary probes itself. Prints nothing
    /// on success.
    Healthcheck {
        /// Absolute URL to probe; overrides derivation from `server.ops_bind`
        /// for remapped ports, reverse-proxied setups, or diagnostics.
        #[arg(long)]
        url: Option<String>,
        /// Combined connect + read deadline in seconds; exceeding it is a
        /// failure.
        #[arg(long, default_value_t = 2)]
        timeout: u64,
    },
    /// Find ONVIF devices on the local network with a WS-Discovery
    /// multicast probe and print what answered. With credentials it also
    /// resolves each device's RTSP stream URI and emits ready-to-paste
    /// `[cameras.<label>]` TOML (docs/stream/onvif.md).
    Discover(DiscoverArgs),
    /// Test a camera against Falcon: `falcon camera doctor` runs it
    /// through the real ingest, record, analysis and ONVIF pipeline and
    /// prints a redacted `falcon-camera-report/v2` document with a pass,
    /// warn or fail verdict; `falcon camera verify` checks such a document
    /// (docs/reference/camera-report-v2.md).
    Camera(CameraArgs),
    /// Administer accounts directly in the database, for when no admin can
    /// sign in: `falcon admin create <username>` makes a local account
    /// (the first admin by default), reading its password from
    /// `--password-env` or standard input.
    Admin(AdminArgs),
    /// Sign in to a running server as a local account and keep the session
    /// for the commands that talk to one. None of them reads `--config`.
    Login(LoginArgs),
    /// End the session `falcon login` keeps, on the server and here.
    Logout,
    /// Manage the cameras of a running server. `falcon camera` tests one
    /// before it is added.
    Cameras(CamerasArgs),
    /// Manage the accounts of a running server and the cameras each may
    /// see. `falcon admin create` makes the first.
    Users(UsersArgs),
    /// Make an MP4 of a camera's footage on a running server and download
    /// it.
    Export(ExportArgs),
    /// Install the pinned ONNX models: `falcon models fetch` downloads each
    /// from the built-in manifest and installs it only once its SHA-256
    /// matches (adr/0055).
    Models(ModelsArgs),
}

/// `falcon config ...`.
#[derive(Debug, Subcommand)]
pub(crate) enum ConfigCommand {
    /// Move cameras and the ingest, detection, face, plates, search,
    /// descriptions and audio settings from
    /// a TOML file into the database the configuration names. The file has
    /// the shape the single configuration file used to have, so an old
    /// `falcon.toml` imports as it is; each camera's password is read from
    /// the variable its `password_env` names and sealed under the master
    /// key. A running server applies the result within ten seconds.
    Import {
        /// The file to import.
        file: PathBuf,
    },
}
