//! What a run was asked to try, and with what.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, WrapErr as _};
use falcon_core::{CameraPassword, RtspTransport};
use falcon_ingest::{CameraIngest, OnvifClient};
use falcon_vision::BatchDetector;
use url::Url;

use super::redact::Redactor;
use super::source::{derive_onvif_endpoint, onvif_credentials, rtsp_ingest};
use crate::args::DoctorArgs;

/// Where the inference pass gets its detector.
pub enum DetectorPlan {
    /// No inference pass.
    None,
    /// Load this YOLO ONNX model through ONNX Runtime.
    Model(PathBuf),
    /// Use this detector.
    Detector(Arc<dyn BatchDetector>),
}

impl std::fmt::Debug for DetectorPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Model(path) => f.debug_tuple("Model").field(path).finish(),
            Self::Detector(d) => f.debug_tuple("Detector").field(&d.name()).finish(),
        }
    }
}

/// Everything one run needs. Built from the command line by
/// [`run`](super::run), or by hand around any [`CameraIngest`].
pub struct DoctorPlan {
    pub main: Arc<dyn CameraIngest>,
    pub sub: Option<Arc<dyn CameraIngest>>,
    /// Deadline for each stream to open and characterise itself.
    pub probe_timeout: Duration,
    /// How long to record; `None` skips the record stage.
    pub record_window: Option<Duration>,
    /// How long to decode the analysis source.
    pub analysis_window: Duration,
    pub detector: DetectorPlan,
    /// The ONVIF client and how long to pull events; `None` skips ONVIF.
    pub onvif: Option<(OnvifClient, Duration)>,
    /// Where to write the JPEG still.
    pub snapshot: Option<PathBuf>,
    /// A directory the record stage may fill; the caller removes it.
    pub scratch: PathBuf,
}

impl std::fmt::Debug for DoctorPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DoctorPlan")
            .field("main", &self.main.camera_id())
            .field("sub", &self.sub.as_ref().map(|s| s.camera_id()))
            .field("probe_timeout", &self.probe_timeout)
            .field("record_window", &self.record_window)
            .field("analysis_window", &self.analysis_window)
            .field("detector", &self.detector)
            .field("onvif", &self.onvif.is_some())
            .finish_non_exhaustive()
    }
}

/// One camera to test, whoever named it: the command line or the API.
#[derive(Clone)]
pub struct Target {
    /// The recorded stream. Credentials inline in it, percent-encoded, are
    /// used where `credentials` names none.
    pub main: Url,
    /// The analysis substream.
    pub sub: Option<Url>,
    pub transport: RtspTransport,
    /// User name and password for RTSP and ONVIF.
    pub credentials: Option<(String, String)>,
    pub onvif: OnvifTarget,
}

impl std::fmt::Debug for Target {
    /// Names neither the streams nor the credentials: a camera URL can
    /// carry a password anywhere in it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("sub", &self.sub.is_some())
            .field("transport", &self.transport)
            .finish_non_exhaustive()
    }
}

/// Which ONVIF device service a [`Target`] is tested at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnvifTarget {
    /// None: the ONVIF checks are skipped.
    Skip,
    /// `http://{main stream's host}/onvif/device_service`.
    Conventional,
    At(Url),
}

/// How long the stages of a run may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Deadline for each stream to answer and characterise itself.
    pub probe: Duration,
    /// How long to record; zero skips the record stage.
    pub record: Duration,
    /// How long to decode the analysis source.
    pub analysis: Duration,
    /// How long to pull ONVIF events.
    pub events: Duration,
}

/// The run that tests `target`, without an inference pass or a still, with
/// the record stage writing under `scratch`; and the redactor that has
/// learnt every secret and host `target` names.
///
/// # Errors
///
/// A stream that is not RTSP, or a conventional ONVIF address for a stream
/// without a host.
pub fn plan(target: &Target, timing: Timing, scratch: &Path) -> Result<(DoctorPlan, Redactor)> {
    let mut redactor = Redactor::new();
    redactor.learn_url(&target.main);
    if let Some(sub) = &target.sub {
        redactor.learn_url(sub);
    }
    if let OnvifTarget::At(onvif) = &target.onvif {
        redactor.learn_url(onvif);
    }
    let credentials = target.credentials.as_ref();
    if let Some((user, password)) = credentials {
        redactor.learn(user);
        redactor.learn(password);
    }

    let main = rtsp_ingest(&target.main, target.transport, credentials)?;
    let sub = target
        .sub
        .as_ref()
        .map(|url| rtsp_ingest(url, target.transport, credentials))
        .transpose()?;

    let endpoint = match &target.onvif {
        OnvifTarget::Skip => None,
        OnvifTarget::At(url) => Some(url.clone()),
        OnvifTarget::Conventional => Some(
            derive_onvif_endpoint(&target.main)
                .ok_or_else(|| eyre::eyre!("cannot derive an ONVIF endpoint; pass --onvif"))?,
        ),
    };
    let onvif = endpoint.map(|endpoint| {
        let timeout = timing
            .probe
            .clamp(Duration::from_secs(1), Duration::from_secs(10));
        let mut client = OnvifClient::new(endpoint).with_timeout(timeout);
        if let Some((user, password)) = onvif_credentials(credentials, &target.main) {
            client = client.with_password(user, CameraPassword::new(password));
        }
        (client, timing.events)
    });

    let plan = DoctorPlan {
        main,
        sub,
        probe_timeout: timing.probe,
        record_window: (!timing.record.is_zero()).then_some(timing.record),
        analysis_window: timing.analysis,
        detector: DetectorPlan::None,
        onvif,
        snapshot: None,
        scratch: scratch.to_path_buf(),
    };
    Ok((plan, redactor))
}

/// The camera `args` names. Reads the `--password-env` variable.
pub(super) fn target(args: &DoctorArgs) -> Result<Target> {
    let password = match &args.password_env {
        Some(name) => Some(
            std::env::var(name)
                .wrap_err_with(|| format!("--password-env names {name}, which is not set"))?,
        ),
        None => None,
    };
    let onvif = match &args.onvif {
        _ if args.no_onvif => OnvifTarget::Skip,
        Some(url) => OnvifTarget::At(url.clone()),
        None => OnvifTarget::Conventional,
    };
    Ok(Target {
        main: args.url.clone(),
        sub: args.sub_url.clone(),
        transport: RtspTransport::from(args.transport),
        credentials: args.user.clone().zip(password),
        onvif,
    })
}
