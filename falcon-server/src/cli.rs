//! Command-line interface for the `falcon` binary.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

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
pub(crate) enum Command {
    /// Start the HTTP / GraphQL / HLS server.
    Serve,
    /// Apply any pending database migrations and exit.
    Migrate,
    /// Validate the configuration file and exit. Useful in CI.
    ConfigValidate,
    /// Print a base64-encoded random 32-byte master key to stdout. Use this
    /// to bootstrap the at-rest encryption key.
    GenerateKey,
}
