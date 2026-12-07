//! Arguments for the operator subcommands this crate implements.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use url::Url;

/// Arguments for `falcon discover` (server/runtime.md, stream/onvif.md).
#[derive(Debug, Args)]
pub struct DiscoverArgs {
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
pub struct CameraTestArgs {
    /// The RTSP stream to probe. Inline `user:pass@` credentials are
    /// honored and stripped before the report is assembled. Mutually
    /// exclusive with `--camera`.
    #[arg(long, conflicts_with_all = ["camera", "verify"])]
    pub url: Option<Url>,

    /// Probe a camera declared in a configuration import file (by its
    /// `[cameras.<label>]` label, the `falcon config import` format) named
    /// with `--config`, reusing its URL, credentials, and transport.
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
    pub fn redact_effective(&self) -> bool {
        !self.no_redact
    }
}

/// `--transport` values, mirroring `falcon_core::RtspTransport`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TransportArg {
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

/// Arguments for `falcon admin` (adr/0039).
#[derive(Debug, Args)]
pub struct AdminArgs {
    #[command(subcommand)]
    pub command: AdminCommand,
}

/// What `falcon admin` does.
#[derive(Debug, Subcommand)]
pub enum AdminCommand {
    /// Create a local account, the first admin included, directly in the
    /// database. Runs pending migrations first.
    Create(CreateAccountArgs),
}

/// Arguments for `falcon admin create`.
#[derive(Debug, Args)]
pub struct CreateAccountArgs {
    /// The account's username: lowercased, 1 to 64 of `a-z`, `0-9`, `.`,
    /// `_`, `-` and `@`.
    pub username: String,

    /// The account's role.
    #[arg(long, value_enum, default_value_t = RoleArg::Admin)]
    pub role: RoleArg,

    /// Name of the environment variable holding the password. Without it
    /// the password is read from the first line of standard input. Never
    /// the password itself: process listings are world-readable.
    #[arg(long)]
    pub password_env: Option<String>,

    /// Let a viewer or operator see every camera, present and future. An
    /// admin always does.
    #[arg(long)]
    pub all_cameras: bool,
}

/// `--role` values, mirroring the account roles (adr/0005).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RoleArg {
    Viewer,
    Operator,
    Admin,
}
