//! Arguments of the commands that talk to a running server.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use jiff::Timestamp;
use url::Url;
use uuid::Uuid;

use super::coverage::CoverageArgs;
use crate::args::{RoleArg, TransportArg};

/// Arguments for `falcon login`.
#[derive(Debug, Args)]
pub struct LoginArgs {
    /// The local account to sign in as.
    pub username: String,

    /// The server's address, e.g. `https://falcon.example.com`. Without it
    /// the server signed in to last.
    #[arg(long)]
    pub server: Option<Url>,

    /// Name of the environment variable holding the password. Without it
    /// the password is asked for on a terminal, or read from the first line
    /// of standard input. Never the password itself: process listings are
    /// world-readable.
    #[arg(long, value_name = "VAR")]
    pub password_env: Option<String>,

    #[command(flatten)]
    pub tls: TlsArgs,
}

/// How to reach a server whose edge asks for a client certificate, or has
/// one of a private CA. `falcon login` saves the paths with the session, for
/// the commands after it; the files must stay where they are.
#[derive(Debug, Default, Args)]
pub struct TlsArgs {
    /// A PEM file with the client certificate to present, and any
    /// intermediate ones.
    #[arg(long, global = true, value_name = "FILE")]
    pub client_cert: Option<PathBuf>,

    /// A PEM file with the client certificate's private key, unencrypted.
    /// Without it the key is read from the certificate's file.
    #[arg(long, global = true, value_name = "FILE", requires = "client_cert")]
    pub client_key: Option<PathBuf>,

    /// A PEM file of CA certificates to trust beside the system's.
    #[arg(long, global = true, value_name = "FILE")]
    pub ca_cert: Option<PathBuf>,
}

/// Which server a command talks to, as whom, and how it answers.
#[derive(Debug, Args)]
pub struct RemoteArgs {
    /// The server's address. Without it the one `falcon login` signed in
    /// to, whose session is never sent to another server.
    #[arg(long, global = true)]
    pub server: Option<Url>,

    /// Name of an environment variable holding an API token (or an OIDC
    /// access token) to use in place of the session `falcon login` saved.
    #[arg(long, global = true, value_name = "VAR")]
    pub token_env: Option<String>,

    /// Print the API's JSON instead of text for reading.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(flatten)]
    pub tls: TlsArgs,
}

/// Arguments for `falcon cameras`.
#[derive(Debug, Args)]
pub struct CamerasArgs {
    #[command(flatten)]
    pub remote: RemoteArgs,

    #[command(subcommand)]
    pub command: CamerasCommand,
}

/// What `falcon cameras` does. `<CAMERA>` is a camera's name or its id.
#[derive(Debug, Subcommand)]
// `Add` and `Update` carry every setting; the enum is parsed once per process.
#[allow(clippy::large_enum_variant)]
pub enum CamerasCommand {
    /// List the cameras the caller may see, by name.
    List,
    /// Show one camera with its settings. Its credentials are never shown.
    Show {
        #[arg(value_name = "CAMERA")]
        camera: String,
    },
    /// Add a camera, which starts recording at once. Settings left out take
    /// their defaults.
    Add {
        /// Its name. Give each camera its own: a name two of them share
        /// identifies neither to these commands.
        name: String,
        /// An `rtsp://` URL without credentials in it.
        url: Url,
        #[command(flatten)]
        changes: CameraChangeArgs,
    },
    /// Change a camera; what is left out keeps its value.
    Update {
        #[arg(value_name = "CAMERA")]
        camera: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        url: Option<Url>,
        /// Remove the stored credentials.
        #[arg(long, conflicts_with = "username")]
        clear_credentials: bool,
        #[command(flatten)]
        changes: CameraChangeArgs,
    },
    /// Measure how much of a time range was recorded, and list the gaps.
    Coverage(CoverageArgs),
    /// Remove a camera and delete everything it recorded.
    Remove {
        #[arg(value_name = "CAMERA")]
        camera: String,
        /// Confirm that its footage is to be deleted.
        #[arg(long)]
        yes: bool,
    },
}

/// What can be set on a camera, new or not. The server owns each default
/// and range.
#[derive(Debug, Default, Args)]
pub struct CameraChangeArgs {
    /// RTSP transport.
    #[arg(long, value_enum)]
    pub transport: Option<TransportArg>,

    /// The camera's user name, stored sealed under the master key.
    #[arg(long, requires = "password_env")]
    pub username: Option<String>,

    /// Name of the environment variable holding the camera's password.
    #[arg(long, value_name = "VAR", requires = "username")]
    pub password_env: Option<String>,

    /// A lower-resolution stream to analyse instead of the main one; ""
    /// for none.
    #[arg(long, value_name = "URL")]
    pub substream_url: Option<String>,

    /// The camera's ONVIF device service; "" for none.
    #[arg(long, value_name = "URL")]
    pub onvif_url: Option<String>,

    /// Subscribe to the camera's ONVIF events.
    #[arg(long, value_name = "BOOL")]
    pub onvif_events: Option<bool>,

    /// Where motion comes from.
    #[arg(long, value_enum)]
    pub motion_source: Option<MotionSourceArg>,

    /// How long an ONVIF motion event holds motion on.
    #[arg(long, value_name = "SECONDS")]
    pub onvif_motion_hold_seconds: Option<f64>,

    /// Longest an ONVIF alarm is believed.
    #[arg(long, value_name = "SECONDS")]
    pub onvif_max_alarm_seconds: Option<f64>,

    /// Target segment length.
    #[arg(long, value_name = "SECONDS")]
    pub segment_duration_seconds: Option<f64>,

    /// Serve live view as low-latency HLS.
    #[arg(long, value_name = "BOOL")]
    pub llhls: Option<bool>,

    /// Low-latency part length.
    #[arg(long, value_name = "SECONDS")]
    pub part_duration_seconds: Option<f64>,

    /// Fraction of the frame that must change to be motion.
    #[arg(long, value_name = "FRACTION")]
    pub motion_sensitivity: Option<f64>,

    /// Luma change a pixel needs to count.
    #[arg(long, value_name = "LUMA")]
    pub motion_luma_threshold: Option<u8>,

    /// How long recording continues after motion stops.
    #[arg(long, value_name = "SECONDS")]
    pub motion_cooldown_seconds: Option<f64>,

    /// Run object detection, when it is on globally.
    #[arg(long, value_name = "BOOL")]
    pub detection_enabled: Option<bool>,

    /// Run face recognition, when it is on globally.
    #[arg(long, value_name = "BOOL")]
    pub face_enabled: Option<bool>,

    /// Take audio for the camera's speaker, over its ONVIF backchannel.
    #[arg(long, value_name = "BOOL")]
    pub talkback_enabled: Option<bool>,
}

/// `--motion-source` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MotionSourceArg {
    Luma,
    Onvif,
    Both,
}

/// Arguments for `falcon users`.
#[derive(Debug, Args)]
pub struct UsersArgs {
    #[command(flatten)]
    pub remote: RemoteArgs,

    #[command(subcommand)]
    pub command: UsersCommand,
}

/// What `falcon users` does. `<USER>` is an account's username or its id;
/// `<CAMERA>` a camera's name or its id.
#[derive(Debug, Subcommand)]
pub enum UsersCommand {
    /// List the accounts.
    List,
    /// Show one account and the cameras granted to it.
    Show {
        #[arg(value_name = "USER")]
        user: String,
    },
    /// Create a local account.
    Create {
        /// The account's username: lowercased, 1 to 64 of `a-z`, `0-9`,
        /// `.`, `_`, `-` and `@`.
        username: String,
        #[arg(long, value_enum)]
        role: RoleArg,
        #[arg(long)]
        display_name: Option<String>,
        /// Name of the environment variable holding the password. Without
        /// it the password is asked for on a terminal, or read from the
        /// first line of standard input.
        #[arg(long, value_name = "VAR")]
        password_env: Option<String>,
        /// Let it see every camera, present and future. An admin always
        /// does; any other account sees only what it is granted.
        #[arg(long)]
        all_cameras: bool,
    },
    /// Change an account; what is left out keeps its value.
    Update {
        #[arg(value_name = "USER")]
        user: String,
        #[arg(long, value_enum)]
        role: Option<RoleArg>,
        #[arg(long)]
        display_name: Option<String>,
        /// Name of the environment variable holding a new password, which
        /// signs the account out everywhere.
        #[arg(long, value_name = "VAR")]
        password_env: Option<String>,
        #[arg(long, value_name = "BOOL")]
        all_cameras: Option<bool>,
        /// Disabling an account signs it out everywhere.
        #[arg(long, value_name = "BOOL")]
        disabled: Option<bool>,
    },
    /// Delete an account.
    Delete {
        #[arg(value_name = "USER")]
        user: String,
    },
    /// End every session of an account. Its API tokens keep working.
    SignOut {
        #[arg(value_name = "USER")]
        user: String,
    },
    /// Let an account see cameras, beside those it already may.
    Grant {
        #[arg(value_name = "USER")]
        user: String,
        #[arg(value_name = "CAMERA", required = true)]
        cameras: Vec<String>,
    },
    /// Take cameras back from an account. One it may see through a camera
    /// group stays visible.
    Revoke {
        #[arg(value_name = "USER")]
        user: String,
        #[arg(value_name = "CAMERA", required = true)]
        cameras: Vec<String>,
    },
}

/// Arguments for `falcon export`.
#[derive(Debug, Args)]
pub struct ExportArgs {
    #[command(flatten)]
    pub remote: RemoteArgs,

    #[command(subcommand)]
    pub command: ExportCommand,
}

/// What `falcon export` does. `<EXPORT>` is an export job's id.
#[derive(Debug, Subcommand)]
pub enum ExportCommand {
    /// Make an MP4 of a camera's footage, at most 6 hours of it. With
    /// `--output` it waits for the job and downloads the file, and its
    /// signed manifest to `<FILE>.manifest.json`; without, it
    /// prints the job for `falcon export download`.
    Create {
        /// The camera's name or its id.
        #[arg(value_name = "CAMERA")]
        camera: String,
        /// Start of the range, e.g. `2026-12-01T08:00:00Z`.
        #[arg(long, value_name = "TIME")]
        from: Timestamp,
        /// End of the range. The file may start and end up to one fragment
        /// outside it.
        #[arg(long, value_name = "TIME")]
        to: Timestamp,
        /// Make a timelapse that plays this many times faster.
        #[arg(long, value_name = "TIMES", conflicts_with = "duration")]
        speed: Option<u32>,
        /// Make a timelapse that plays for this many seconds.
        #[arg(long, value_name = "SECONDS")]
        duration: Option<u32>,
        /// Where to write the MP4.
        #[arg(long, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Replace the file if it exists.
        #[arg(long, requires = "output")]
        force: bool,
    },
    /// List the export jobs the server still holds: they are forgotten an
    /// hour after they finish, and when it restarts.
    List,
    /// Show one export job.
    Show {
        #[arg(value_name = "EXPORT")]
        export: Uuid,
    },
    /// Download an export and its signed manifest, which goes to
    /// `<FILE>.manifest.json`, waiting for its job if it is not ready.
    Download {
        #[arg(value_name = "EXPORT")]
        export: Uuid,
        #[command(flatten)]
        destination: DestinationArgs,
    },
    /// Print the public key the server signs exports with. Keep it apart
    /// from the exports: `falcon export verify` needs it.
    Key,
    /// Check a file against its signed manifest: that the server with this
    /// key made it, and that nobody changed it since. Needs no server.
    Verify {
        /// The MP4.
        file: PathBuf,
        /// The server's public key, as `falcon export key` printed it.
        #[arg(long, value_name = "KEY")]
        key: String,
        /// The manifest, if not `<FILE>.manifest.json`.
        #[arg(long, value_name = "FILE")]
        manifest: Option<PathBuf>,
    },
    /// Forget an export job, cancelling it if it has not finished.
    Delete {
        #[arg(value_name = "EXPORT")]
        export: Uuid,
    },
}

/// Where a download goes.
#[derive(Debug, Args)]
pub struct DestinationArgs {
    /// Where to write the MP4.
    #[arg(long, value_name = "FILE")]
    pub output: PathBuf,

    /// Replace the file if it exists.
    #[arg(long)]
    pub force: bool,
}
