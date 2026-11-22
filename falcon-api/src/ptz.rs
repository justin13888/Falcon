//! PTZ backend boundary for the GraphQL PTZ surface (api/graphql.md D9).
//!
//! The schema's PTZ mutations translate their normalized inputs into calls
//! on this trait; the composition root implements it over the ONVIF Profile
//! S client (`falcon_ingest::onvif`, server/wiring.md), and tests inject a
//! stub — exactly the [`crate::CameraLifecycle`] pattern. The trait speaks
//! the ONVIF client's own vector types so the GraphQL layer stays a
//! translation, not a reinterpretation (stream/onvif.md).

use std::time::Duration;

use async_trait::async_trait;
use falcon_core::CameraId;
use falcon_ingest::{PtzPreset, PtzVector};

/// Why a PTZ command could not be executed. The GraphQL layer maps this onto
/// the pinned error contract (api/graphql.md PTZ): [`NotSupported`] becomes
/// a `NOT_FOUND` field error (no ONVIF endpoint configured, or the device
/// reports no PTZ service), everything else is a 500-class
/// `ApiError::Internal`.
///
/// [`NotSupported`]: PtzCommandError::NotSupported
#[derive(Debug, thiserror::Error)]
pub enum PtzCommandError {
    /// The camera cannot do PTZ: no ONVIF endpoint is configured for it, or
    /// the device answered but advertises no PTZ service / no PTZ-capable
    /// media profile.
    #[error("camera has no PTZ capability: {0}")]
    NotSupported(String),
    /// The device (or the transport to it) rejected the command.
    #[error("ptz command failed: {0}")]
    Device(String),
}

/// The GraphQL PTZ mutations' bridge to the ONVIF PTZ service. One
/// implementation per composition root (`OnvifPtzBackend` in
/// `falcon-server`); tests use a stub or [`NoPtzBackend`].
///
/// All coordinates are already validated and normalized by the schema layer
/// before they reach this trait; implementations translate them verbatim
/// into ONVIF calls (api/graphql.md D9).
#[async_trait]
pub trait PtzBackend: Send + Sync {
    /// Whether `camera_id` has an ONVIF endpoint configured — the cheap,
    /// config-derived capability signal behind `Camera.ptzSupported`
    /// (api/graphql.md). Deliberately **not** a live device probe: listing
    /// cameras must never fan out SOAP calls.
    async fn supports(&self, camera_id: CameraId) -> bool;

    /// ONVIF `ContinuousMove`: start moving at `velocity` until [`stop`]
    /// or the device-enforced `timeout` deadman elapses.
    ///
    /// [`stop`]: PtzBackend::stop
    async fn continuous_move(
        &self,
        camera_id: CameraId,
        velocity: PtzVector,
        timeout: Option<Duration>,
    ) -> Result<(), PtzCommandError>;

    /// ONVIF `Stop`: halt pan/tilt and/or zoom motion.
    async fn stop(
        &self,
        camera_id: CameraId,
        pan_tilt: bool,
        zoom: bool,
    ) -> Result<(), PtzCommandError>;

    /// ONVIF `AbsoluteMove` to `position`, optionally at `speed`.
    async fn absolute_move(
        &self,
        camera_id: CameraId,
        position: PtzVector,
        speed: Option<PtzVector>,
    ) -> Result<(), PtzCommandError>;

    /// ONVIF `RelativeMove` by `translation`, optionally at `speed`.
    async fn relative_move(
        &self,
        camera_id: CameraId,
        translation: PtzVector,
        speed: Option<PtzVector>,
    ) -> Result<(), PtzCommandError>;

    /// ONVIF `GotoPreset`: recall a device-side preset by its opaque token.
    async fn goto_preset(
        &self,
        camera_id: CameraId,
        preset_token: &str,
    ) -> Result<(), PtzCommandError>;

    /// ONVIF `GetPresets`: the device's stored presets (the `ptzPresets`
    /// query). Falcon stores no preset state of its own (api/graphql.md D9).
    async fn presets(&self, camera_id: CameraId) -> Result<Vec<PtzPreset>, PtzCommandError>;
}

/// Inert [`PtzBackend`] for tests and tools that exercise the GraphQL schema
/// without ONVIF wiring: no camera supports PTZ and every command refuses
/// with [`PtzCommandError::NotSupported`].
#[derive(Debug, Default, Clone, Copy)]
pub struct NoPtzBackend;

impl NoPtzBackend {
    fn refuse<T>() -> Result<T, PtzCommandError> {
        Err(PtzCommandError::NotSupported(
            "no ONVIF endpoint configured".to_string(),
        ))
    }
}

#[async_trait]
impl PtzBackend for NoPtzBackend {
    async fn supports(&self, _camera_id: CameraId) -> bool {
        false
    }

    async fn continuous_move(
        &self,
        _camera_id: CameraId,
        _velocity: PtzVector,
        _timeout: Option<Duration>,
    ) -> Result<(), PtzCommandError> {
        Self::refuse()
    }

    async fn stop(
        &self,
        _camera_id: CameraId,
        _pan_tilt: bool,
        _zoom: bool,
    ) -> Result<(), PtzCommandError> {
        Self::refuse()
    }

    async fn absolute_move(
        &self,
        _camera_id: CameraId,
        _position: PtzVector,
        _speed: Option<PtzVector>,
    ) -> Result<(), PtzCommandError> {
        Self::refuse()
    }

    async fn relative_move(
        &self,
        _camera_id: CameraId,
        _translation: PtzVector,
        _speed: Option<PtzVector>,
    ) -> Result<(), PtzCommandError> {
        Self::refuse()
    }

    async fn goto_preset(
        &self,
        _camera_id: CameraId,
        _preset_token: &str,
    ) -> Result<(), PtzCommandError> {
        Self::refuse()
    }

    async fn presets(&self, _camera_id: CameraId) -> Result<Vec<PtzPreset>, PtzCommandError> {
        Self::refuse()
    }
}
