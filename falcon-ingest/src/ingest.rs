//! Camera ingest trait + implementations.
//!
//! The trait is the only contract the recorder / CV pipeline see; concrete
//! implementations are picked at startup by `falcon-server` based on the
//! camera's URL scheme. Test code uses [`SyntheticCameraIngest`].

mod failure;
mod rtsp;
mod synthetic;
mod tracks;

use async_trait::async_trait;
use falcon_core::CameraId;
use futures::Stream;
use retina::client::Credentials;

use falcon_media::StreamError;
use falcon_media::{MediaFrame, StreamParameters};

pub(crate) use failure::map_stream_error;
pub use rtsp::RetinaCameraIngest;
pub use synthetic::SyntheticCameraIngest;

/// Stream of media frames from a single camera. Returned by
/// [`CameraIngest::start`].
pub type FrameStream =
    std::pin::Pin<Box<dyn Stream<Item = Result<MediaFrame, StreamError>> + Send>>;

/// Source of media for one camera.
///
/// Implementations are typically constructed lazily: the constructor records
/// the URL + credentials and `start` opens the actual connection. This lets
/// the supervisor restart a misbehaving camera without re-resolving config.
#[async_trait]
pub trait CameraIngest: Send + Sync + 'static {
    /// The camera this ingest is bound to. Returned for tracing context.
    fn camera_id(&self) -> CameraId;

    /// Open the source and return its parameters (codecs, resolution) plus
    /// a stream of frames. The stream ends when the upstream disconnects.
    async fn start(&self) -> Result<(StreamParameters, FrameStream), StreamError>;
}

// ---------------------------------------------------------------------------
// Retina RTSP camera ingest (production ingest for `rtsp://` cameras).
// ---------------------------------------------------------------------------

/// User-Agent sent on every RTSP request.
pub(crate) const USER_AGENT: &str = "falcon";

/// Resolve camera credentials from a username and the env var named by
/// `password_env`, using `lookup` to read the environment (injectable so the
/// logic is testable without mutating process env). `Ok(None)` is anonymous; a
/// missing password env var is a `StreamError::Ingest` (stream/ingest.md:
/// credentials resolved at `start`, password never in config).
fn build_credentials(
    username: Option<&str>,
    password_env: Option<&str>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<Credentials>, StreamError> {
    match (username, password_env) {
        (Some(username), Some(env_key)) => {
            let password = lookup(env_key).ok_or_else(|| {
                StreamError::Ingest(format!(
                    "camera password env var `{env_key}` is unset or unreadable"
                ))
            })?;
            Ok(Some(Credentials {
                username: username.to_string(),
                password,
            }))
        }
        // Rejected by config validation, but handled defensively.
        (Some(_), None) => Err(StreamError::Ingest(
            "camera username set without password_env".to_string(),
        )),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests;
