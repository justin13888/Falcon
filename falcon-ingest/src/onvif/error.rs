//! Error taxonomy for the ONVIF client (stream/onvif.md).
//!
//! ONVIF errors get their own enum rather than variants on
//! [`StreamError`](falcon_media::StreamError): the media pipeline's one-enum rule
//! (stream/ingest.md D5) is scoped to the frame path, whose sole error
//! consumer — the supervisor — only distinguishes `Shutdown` from everything
//! else. The ONVIF client's consumers (`falcon camera doctor` and
//! `falcon discover`) need the opposite: granular, typed failures they can map to
//! distinct API errors and exit codes (stream/onvif.md D4).

use std::time::Duration;

/// A failure talking ONVIF to a device. Every variant is a clean, typed
/// failure — a malformed or hostile response can never panic the caller.
#[derive(Debug, thiserror::Error)]
pub enum OnvifError {
    /// The HTTP request could not be sent or the response could not be read
    /// (connection refused, DNS, TLS, mid-body disconnect).
    #[error("onvif transport error: {0}")]
    Transport(String),

    /// The device answered with a non-success HTTP status and no parseable
    /// SOAP fault in the body.
    #[error("onvif device returned http {status}")]
    Http {
        /// The HTTP status code the device answered with.
        status: u16,
    },

    /// The device rejected the request as unauthenticated or unauthorized
    /// (HTTP 401/403). Usually wrong WS-UsernameToken credentials, or a
    /// device that insists on HTTP-level auth (out of scope, D3).
    #[error("onvif device refused credentials (http {status})")]
    Unauthorized {
        /// The HTTP status code the device answered with (401 or 403).
        status: u16,
    },

    /// The device answered with a well-formed SOAP fault.
    #[error("onvif soap fault [{code}]: {reason}")]
    Fault {
        /// Concatenated fault `Code/Value` (+ `Subcode/Value` when present),
        /// e.g. `s:Sender/ter:NotAuthorized`.
        code: String,
        /// The human-readable `Reason/Text`, empty when the device sent none.
        reason: String,
    },

    /// The response was not the shape the operation requires: unparseable
    /// XML, a missing mandatory element, an over-long body, or an invalid
    /// value where a URL/number was expected.
    #[error("malformed onvif response: {0}")]
    Parse(String),

    /// Credentials could not be resolved: `username` set without
    /// `password_env`, or the named env var is missing/unreadable. Mirrors
    /// the RTSP ingest's credential scheme (configuration.md D5).
    #[error("onvif credentials: {0}")]
    Credentials(String),

    /// The request did not complete within the client's timeout budget.
    #[error("onvif {phase} timed out after {after:?}")]
    Timeout {
        /// Which operation timed out (e.g. `soap-call`).
        phase: &'static str,
        /// The budget that expired.
        after: Duration,
    },

    /// Socket-level failure during WS-Discovery (bind, send, receive).
    #[error("ws-discovery io error: {0}")]
    Io(#[from] std::io::Error),
}
