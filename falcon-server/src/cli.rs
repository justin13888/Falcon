//! Command-line interface for the `falcon` binary.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use url::Url;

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
// `CameraTest` carries a full flag struct while the unit variants carry
// nothing; the enum is parsed exactly once per process, and boxing the
// variant fights clap's derive for no runtime benefit.
#[allow(clippy::large_enum_variant)]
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
    /// Probe the server's own liveness endpoint (`/health/live`) and exit `0`
    /// when it answers 200, nonzero otherwise. Written for exec-form container
    /// `HEALTHCHECK` invocation: the distroless image has no shell and no
    /// curl, so the binary probes itself. Prints nothing on success.
    Healthcheck {
        /// Absolute URL to probe; overrides derivation from `server.bind` for
        /// split binds, reverse-proxied setups, or diagnostics.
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
    /// Probe one camera — RTSP stream characteristics plus ONVIF device
    /// identity — and print a `falcon-camera-report/v1` JSON document to
    /// stdout for the community compatibility program
    /// (docs/operations/camera-compatibility.md). `--verify` instead
    /// validates an existing report against the schema and consistency
    /// rules.
    CameraTest(CameraTestArgs),
}

/// Arguments for `falcon discover` (server/runtime.md, stream/onvif.md).
#[derive(Debug, Args)]
pub(crate) struct DiscoverArgs {
    /// How long to listen for replies, in seconds. WS-Discovery has no
    /// "that's everyone" signal -- the probe is broadcast and replies
    /// trickle in -- so this is the whole stopping condition.
    #[arg(long, default_value_t = 4)]
    pub timeout: u64,

    /// Probe one address directly instead of the multicast group. Multicast
    /// does not cross subnets or most managed switches' IGMP settings, so a
    /// camera on another VLAN is invisible to a broadcast probe but answers
    /// a directed one.
    #[arg(long)]
    pub target: Option<String>,

    /// ONVIF username used to resolve stream URIs. Without it the probe
    /// reports what devices advertise and stops there -- almost every
    /// camera refuses `GetProfiles` unauthenticated.
    #[arg(long, requires = "onvif_password_env")]
    pub onvif_user: Option<String>,

    /// Name of the environment variable holding the ONVIF password. Never
    /// the password itself: process listings are world-readable.
    #[arg(long, requires = "onvif_user")]
    pub onvif_password_env: Option<String>,

    /// Emit `[cameras.<label>]` TOML blocks instead of the human-readable
    /// listing. Requires credentials, since a config block without a
    /// resolved stream URI would be a template rather than something that
    /// works when pasted.
    #[arg(long)]
    pub toml: bool,
}

/// Arguments for `falcon camera-test` (server/runtime.md).
#[derive(Debug, Args)]
pub(crate) struct CameraTestArgs {
    /// The RTSP stream to probe. Inline `user:pass@` credentials are
    /// honored and stripped before the report is assembled. Mutually
    /// exclusive with `--camera`.
    #[arg(long, conflicts_with_all = ["camera", "verify"])]
    pub url: Option<Url>,

    /// Probe a camera already declared in the config file (by its
    /// `[cameras.<label>]` label), reusing its URL, credentials, and
    /// transport.
    #[arg(long, conflicts_with = "verify")]
    pub camera: Option<String>,

    /// RTSP lower transport, matching `cameras.*.transport`.
    #[arg(long, value_enum, default_value_t = TransportArg::Tcp)]
    pub transport: TransportArg,

    /// Overall deadline for the whole probe, in seconds.
    #[arg(long, default_value_t = 15)]
    pub timeout: u64,

    /// ONVIF device-service URL for `GetDeviceInformation`; defaults to
    /// `http://{rtsp host}/onvif/device_service`.
    #[arg(long)]
    pub onvif: Option<Url>,

    /// ONVIF username. The password is env-indirect via
    /// `--onvif-password-env` — never a CLI argument (process listings are
    /// world-readable).
    #[arg(long, requires = "onvif_password_env")]
    pub onvif_user: Option<String>,

    /// Name of the environment variable holding the ONVIF password.
    #[arg(long, requires = "onvif_user")]
    pub onvif_password_env: Option<String>,

    /// Skip the ONVIF half; emit an RTSP-only (incomplete) report and exit 3.
    #[arg(long)]
    pub no_onvif: bool,

    /// Redact site-identifying data (the ONVIF host) from the report. On by
    /// default: the report's purpose is public submission. Serials are
    /// hashed unconditionally — `--no-redact` never reveals them.
    #[arg(long, overrides_with = "no_redact")]
    pub redact: bool,

    /// Keep the ONVIF device-service host in the report (local diagnostics
    /// only — never submit an unredacted report).
    #[arg(long, overrides_with = "redact")]
    pub no_redact: bool,

    /// Write the report to a file instead of stdout.
    #[arg(long)]
    pub output: Option<PathBuf>,

    /// Validate an existing report JSON against the
    /// `falcon-camera-report/v1` schema and the consistency rules
    /// (camera-compatibility.md anti-fraud rule 4); no probe is run. Exits
    /// nonzero when the report fails.
    #[arg(long)]
    pub verify: Option<PathBuf>,
}

impl CameraTestArgs {
    /// Effective redaction: on unless `--no-redact` was passed.
    #[must_use]
    pub(crate) fn redact_effective(&self) -> bool {
        !self.no_redact
    }
}

/// `--transport` values, mirroring `falcon_core::RtspTransport`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum TransportArg {
    Tcp,
    Udp,
}

impl From<TransportArg> for falcon_core::RtspTransport {
    fn from(value: TransportArg) -> Self {
        match value {
            TransportArg::Tcp => Self::Tcp,
            TransportArg::Udp => Self::Udp,
        }
    }
}
