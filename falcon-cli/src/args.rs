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
    /// The main (recorded) RTSP stream. Inline `user:pass@` credentials,
    /// percent-encoded, sign in to RTSP and ONVIF and never reach the
    /// report; `--user` and `--password-env` win over them.
    #[arg(long)]
    pub url: Url,

    /// The analysis substream. Without it the doctor analyses the main
    /// stream's keyframes, as the server would.
    #[arg(long)]
    pub sub_url: Option<Url>,

    /// User name for RTSP and ONVIF, over any inline in `--url`. The
    /// password comes from `--password-env`, never the command line:
    /// process listings are world-readable.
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
    /// the password is asked for on a terminal, or read from the first line
    /// of standard input. Never the password itself: process listings are
    /// world-readable.
    #[arg(long)]
    pub password_env: Option<String>,

    /// Let a viewer or operator see every camera, present and future. An
    /// admin always does.
    #[arg(long)]
    pub all_cameras: bool,
}

/// Arguments for `falcon models` (adr/0055).
#[derive(Debug, Args)]
pub struct ModelsArgs {
    #[command(subcommand)]
    pub command: ModelsCommand,
}

/// What `falcon models` does.
#[derive(Debug, Subcommand)]
pub enum ModelsCommand {
    /// Download the pinned ONNX models and install each once its SHA-256
    /// matches the manifest. Without `--model` or `--all` it installs the
    /// bundled models, the ones the container image ships. A file already
    /// present and verified is left alone; one with other bytes is
    /// replaced. A mismatch installs nothing and exits nonzero.
    Fetch(FetchArgs),
}

/// Arguments for `falcon models fetch`.
#[derive(Debug, Args)]
pub struct FetchArgs {
    /// Directory to install into: the `models/` the default model paths
    /// resolve against from the server's working directory.
    #[arg(long, default_value = "models")]
    pub dir: PathBuf,

    /// Install this model; repeatable. Models whose license keeps them out
    /// of the image are installed only by name or with `--all`.
    #[arg(long, conflicts_with = "all")]
    pub model: Vec<String>,

    /// Install every pinned model, whatever its license.
    #[arg(long)]
    pub all: bool,

    /// Read this manifest instead of the one built in, e.g. one that points
    /// at a local mirror for an air-gapped site.
    #[arg(long)]
    pub manifest: Option<PathBuf>,
}

/// `--role` values, mirroring the account roles (adr/0005).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RoleArg {
    Viewer,
    Operator,
    Admin,
}
