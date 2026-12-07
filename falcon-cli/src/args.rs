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

/// Arguments for `falcon camera`.
#[derive(Debug, Args)]
pub struct CameraArgs {
    #[command(subcommand)]
    pub command: CameraCommand,
}

/// What `falcon camera` does.
#[derive(Debug, Subcommand)]
// `Doctor` carries a full flag struct; the enum is parsed once per process.
#[allow(clippy::large_enum_variant)]
pub enum CameraCommand {
    /// Run a camera through the real ingest, record, analysis and ONVIF
    /// pipeline and print a redacted `falcon-camera-report/v2` document
    /// with a pass, warn or fail verdict. Exits 0 on pass, 3 on warn and 2
    /// on fail (docs/reference/camera-report-v2.md).
    Doctor(DoctorArgs),
    /// Check a `falcon-camera-report/v2` document against the schema and
    /// the rules that span its fields; exits nonzero when it fails.
    Verify(VerifyArgs),
}

/// Arguments for `falcon camera doctor`. Nothing is read from a Falcon
/// configuration file: the doctor runs on a laptop next to the camera.
#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// The main (recorded) RTSP stream. Inline `user:pass@` credentials
    /// are accepted for RTSP and never reach the report; ONVIF does not
    /// use them, so an authenticated device needs `--user` and
    /// `--password-env`.
    #[arg(long)]
    pub url: Url,

    /// The analysis substream. Without it the doctor analyses the main
    /// stream's keyframes, as the server would.
    #[arg(long)]
    pub sub_url: Option<Url>,

    /// User name for RTSP and ONVIF, and the only way to give ONVIF
    /// credentials. The password comes from `--password-env`, never the
    /// command line: process listings are world-readable.
    #[arg(long, requires = "password_env")]
    pub user: Option<String>,

    /// Name of the environment variable holding the password.
    #[arg(long, requires = "user")]
    pub password_env: Option<String>,

    /// RTSP lower transport.
    #[arg(long, value_enum, default_value_t = TransportArg::Tcp)]
    pub transport: TransportArg,

    /// Deadline for each stream to answer and characterise itself, in
    /// seconds.
    #[arg(long, default_value_t = 15)]
    pub timeout: u64,

    /// How long to record the main stream through the recorder, in
    /// seconds; 0 skips the record stage.
    #[arg(long, default_value_t = 30)]
    pub record_seconds: u64,

    /// How long to decode the analysis source, in seconds.
    #[arg(long, default_value_t = 5)]
    pub analysis_seconds: u64,

    /// A YOLO ONNX model for the inference pass. Needs a loadable ONNX
    /// Runtime, which the static binary cannot load. Without a model the
    /// inference check is skipped.
    #[arg(long)]
    pub model: Option<PathBuf>,

    /// ONVIF device-service URL; defaults to
    /// `http://{rtsp host}/onvif/device_service`.
    #[arg(long, conflicts_with = "no_onvif")]
    pub onvif: Option<Url>,

    /// Skip the ONVIF checks.
    #[arg(long)]
    pub no_onvif: bool,

    /// How long to pull ONVIF events, in seconds.
    #[arg(long, default_value_t = 5)]
    pub events_seconds: u64,

    /// Write the JPEG still here. It shows the camera's scene, so it is
    /// never part of the report.
    #[arg(long)]
    pub snapshot: Option<PathBuf>,

    /// Write the report here instead of stdout.
    #[arg(long)]
    pub output: Option<PathBuf>,
}

/// Arguments for `falcon camera verify`.
#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// The report to check.
    pub report: PathBuf,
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
