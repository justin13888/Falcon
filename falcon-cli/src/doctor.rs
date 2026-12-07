//! `falcon camera doctor`: run one camera through the server's own
//! pipeline and judge it (adr/0048).
//!
//! The run has stages, each observed into [`Observations`]:
//!
//! 1. probe the main stream and the substream ([`probe_stream`]): codec,
//!    profile, frame rate, keyframe interval, parameter sets;
//! 2. record the main stream through the real recorder into a temporary
//!    chunk store, then read every fragment back and demux it, while the
//!    analysis source (the substream, or the main stream's keyframes) is
//!    decoded, searched for motion and encoded as a JPEG still;
//! 3. one inference pass on the last analysed picture, when a model is
//!    given;
//! 4. ONVIF device identity, capabilities and a pull-point subscription.
//!
//! [`assess`] turns the observations into checks and a verdict, a pure
//! function so a run can be judged again without a camera.
//! [`build_report`] writes them as a redacted `falcon-camera-report/v2`
//! document (docs/reference/camera-report-v2.md).

// Diagnostics go to stderr; stdout is the report.
#![allow(clippy::print_stderr)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, WrapErr as _, bail};
use falcon_core::{CameraConfig, CameraId, CameraPassword, RtspTransport};
use falcon_ingest::{CameraIngest, OnvifClient, RetinaCameraIngest, probe_stream};
use falcon_media::VideoCodec;
use falcon_vision::{BatchDetector, ModelStore, OrtYoloDetector, YoloConfig, ensure_ort_runtime};
use url::Url;

use crate::args::{DoctorArgs, VerifyArgs};

mod analysis;
mod bitstream;
mod demux;
mod observe;
mod onvif;
mod record;
mod redact;
mod report;
mod verdict;
mod verify;

#[cfg(test)]
mod tests;

pub use bitstream::{BFrameDetector, h264_first_slice_type};
pub use demux::{DemuxError, Sample, video_samples};
pub use observe::{
    AnalysisObservation, AnalysisSource, BFrameEvidence, EventsObservation, InferenceObservation,
    Observations, OnvifObservations, RecordObservation, SnapshotObservation, Stage,
};
pub use redact::{REDACTED, Redactor, serial_hash};
pub use report::{
    AnalysisBlock, CameraReport, CheckBlock, DeviceBlock, InferenceBlock, OnvifBlock, RecordBlock,
    SCHEMA, SnapshotBlock, StreamBlock, StreamUrls, build_report,
};
pub use verdict::{Assessment, Check, CheckId, Status, Verdict, analysis_source, assess};
pub use verify::check as verify_report;

/// Exit status of a run whose verdict is `fail`; the report was written.
pub const EXIT_FAIL: i32 = 2;
/// Exit status of a run whose verdict is `warn`; the report was written.
pub const EXIT_WARN: i32 = 3;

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

/// Everything one run needs. Built from the command line by [`run`], or
/// by hand around any [`CameraIngest`].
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

/// Run every stage and collect what each observed.
pub async fn diagnose(plan: DoctorPlan) -> Observations {
    let main = probe_stream(plan.main.as_ref(), plan.probe_timeout)
        .await
        .map_err(|e| e.to_string());
    let sub = match &plan.sub {
        Some(sub) => Some(
            probe_stream(sub.as_ref(), plan.probe_timeout)
                .await
                .map_err(|e| e.to_string()),
        ),
        None => None,
    };
    let mut obs = Observations {
        main,
        sub,
        record: observe::Stage::Skipped("not_run"),
        analysis: observe::Stage::Skipped("not_run"),
        inference: observe::Stage::Skipped("not_run"),
        onvif: observe::Stage::Skipped("onvif_skipped"),
        addressed: Vec::new(),
    };

    let record = async {
        match (plan.record_window, &obs.main) {
            (None, _) => observe::Stage::Skipped("record_disabled"),
            (Some(_), Err(_)) => observe::Stage::Skipped("main_unavailable"),
            (Some(window), Ok(_)) => {
                record::record(plan.main.clone(), window, plan.probe_timeout, &plan.scratch).await
            }
        }
    };
    let min_region_side = match &plan.detector {
        DetectorPlan::Detector(d) => d.input_size(),
        DetectorPlan::None | DetectorPlan::Model(_) => YoloConfig::default().input_size,
    };
    let analysis = async {
        let source = analysis_source(&obs);
        let ingest = match source.map(|(s, _)| s) {
            Some(AnalysisSource::Substream) => plan.sub.clone(),
            Some(AnalysisSource::MainKeyframes) => Some(plan.main.clone()),
            None => None,
        };
        match (source, ingest) {
            (Some((source, VideoCodec::H264)), Some(ingest)) => {
                analysis::analyse(analysis::AnalysisPlan {
                    ingest,
                    source,
                    codec: VideoCodec::H264,
                    window: plan.analysis_window,
                    connect_timeout: plan.probe_timeout,
                    min_region_side,
                    snapshot: plan.snapshot.clone(),
                })
                .await
            }
            (Some(_), _) => (observe::Stage::Skipped("analysis_source_not_h264"), None),
            (None, _) => (observe::Stage::Skipped("analysis_source_unavailable"), None),
        }
    };
    let (record, (analysis, candidate)) = tokio::join!(record, analysis);
    obs.record = record;
    obs.analysis = analysis;

    obs.inference = match (&plan.detector, &candidate) {
        (DetectorPlan::None, _) => observe::Stage::Skipped("no_model"),
        (_, None) => observe::Stage::Skipped("no_decoded_picture"),
        (DetectorPlan::Detector(detector), Some(candidate)) => {
            analysis::infer(detector.clone(), None, candidate).await
        }
        (DetectorPlan::Model(path), Some(candidate)) => match load_detector(path).await {
            Ok((detector, provider)) => analysis::infer(detector, Some(provider), candidate).await,
            Err(stage) => stage,
        },
    };

    if let Some((client, window)) = plan.onvif {
        obs.onvif = onvif::onvif(client, window, &mut obs.addressed).await;
    }
    obs
}

/// Load a YOLO model through ONNX Runtime, refusing up front when the
/// runtime cannot be found (always, in the static binary).
async fn load_detector(
    path: &Path,
) -> Result<(Arc<dyn BatchDetector>, String), observe::Stage<InferenceObservation>> {
    ensure_ort_runtime().map_err(|e| observe::Stage::failed("inference_runtime_unavailable", e))?;
    let handle = ModelStore::ensure(path, None)
        .await
        .map_err(|e| observe::Stage::failed("model_unreadable", e))?;
    let loaded =
        tokio::task::spawn_blocking(move || OrtYoloDetector::load(&handle, YoloConfig::default()))
            .await
            .map_err(|e| observe::Stage::failed("model_load_failed", e))?
            .map_err(|e| observe::Stage::failed("model_load_failed", e))?;
    let provider = loaded.provider().as_str().to_string();
    Ok((Arc::new(loaded), provider))
}

/// `falcon camera doctor`.
pub fn run(args: DoctorArgs) -> Result<()> {
    let _guard = falcon_core::init_minimal_stderr("warn")?;
    let scratch = tempfile::Builder::new()
        .prefix("falcon-doctor-")
        .tempdir()
        .wrap_err("cannot create a temporary directory for the record stage")?;
    let (plan, redactor) = prepare(&args, scratch.path())?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let obs = runtime.block_on(diagnose(plan));
    drop(runtime);
    drop(scratch);

    let assessment = assess(&obs);
    let urls = StreamUrls {
        main: args.url.clone(),
        sub: args.sub_url.clone(),
        transport: RtspTransport::from(args.transport),
    };
    let report = build_report(
        &obs,
        &assessment,
        &urls,
        &redactor,
        env!("CARGO_PKG_VERSION"),
        jiff::Timestamp::now(),
    );
    emit(&report, args.output.as_deref())?;
    for check in &report.checks {
        if matches!(check.status, Status::Warn | Status::Fail) {
            eprintln!(
                "camera doctor: {:?} {:?}: {}",
                check.status,
                check.id,
                check.codes.join(", ")
            );
        }
    }
    eprintln!("camera doctor: verdict {:?}", report.verdict);
    match report.verdict {
        Verdict::Pass => Ok(()),
        Verdict::Warn => std::process::exit(EXIT_WARN),
        Verdict::Fail => std::process::exit(EXIT_FAIL),
    }
}

/// The plan [`run`] diagnoses for `args`, with the record stage writing
/// under `scratch`, and the redactor that has learnt every secret and host
/// the command line names. Reads the `--password-env` variable.
pub fn prepare(args: &DoctorArgs, scratch: &Path) -> Result<(DoctorPlan, Redactor)> {
    let password = match &args.password_env {
        Some(name) => Some(
            std::env::var(name)
                .wrap_err_with(|| format!("--password-env names {name}, which is not set"))?,
        ),
        None => None,
    };
    let transport = RtspTransport::from(args.transport);

    let mut redactor = Redactor::new();
    redactor.learn_url(&args.url);
    if let Some(sub) = &args.sub_url {
        redactor.learn_url(sub);
    }
    if let Some(onvif) = &args.onvif {
        redactor.learn_url(onvif);
    }
    for secret in [args.user.as_deref(), password.as_deref()]
        .into_iter()
        .flatten()
    {
        redactor.learn(secret);
    }

    let credentials = args.user.clone().zip(password);
    let main = rtsp_ingest(&args.url, transport, credentials.as_ref())?;
    let sub = args
        .sub_url
        .as_ref()
        .map(|url| rtsp_ingest(url, transport, credentials.as_ref()))
        .transpose()?;

    let onvif = if args.no_onvif {
        None
    } else {
        let endpoint = match &args.onvif {
            Some(url) => url.clone(),
            None => derive_onvif_endpoint(&args.url)
                .ok_or_else(|| eyre::eyre!("cannot derive an ONVIF endpoint; pass --onvif"))?,
        };
        let mut client =
            OnvifClient::new(endpoint).with_timeout(Duration::from_secs(args.timeout.clamp(1, 10)));
        if let Some((user, password)) = onvif_credentials(credentials.as_ref(), &args.url) {
            client = client.with_password(user, CameraPassword::new(password));
        }
        Some((client, Duration::from_secs(args.events_seconds.max(1))))
    };

    let plan = DoctorPlan {
        main,
        sub,
        probe_timeout: Duration::from_secs(args.timeout.max(1)),
        record_window: (args.record_seconds > 0).then(|| Duration::from_secs(args.record_seconds)),
        analysis_window: Duration::from_secs(args.analysis_seconds.max(1)),
        detector: args
            .model
            .clone()
            .map_or(DetectorPlan::None, DetectorPlan::Model),
        onvif,
        snapshot: args.snapshot.clone(),
        scratch: scratch.to_path_buf(),
    };
    Ok((plan, redactor))
}

/// `falcon camera verify`.
pub fn run_verify(args: VerifyArgs) -> Result<()> {
    let raw = std::fs::read_to_string(&args.report)
        .wrap_err_with(|| format!("cannot read {}", args.report.display()))?;
    let report: CameraReport = serde_json::from_str(&raw).wrap_err(
        "not a falcon-camera-report/v2 document (unknown or missing fields are rejected)",
    )?;
    let violations = verify::check(&report);
    if violations.is_empty() {
        println!("report OK ({})", report.schema);
        return Ok(());
    }
    for violation in &violations {
        eprintln!("verify: {violation}");
    }
    bail!(
        "report failed verification ({} violation(s))",
        violations.len()
    );
}

/// An RTSP ingest for `url`. Inline credentials are moved out of the URL
/// (retina refuses them there); explicit ones win over inline ones.
pub fn rtsp_ingest(
    url: &Url,
    transport: RtspTransport,
    credentials: Option<&(String, String)>,
) -> Result<Arc<dyn CameraIngest>> {
    if !matches!(url.scheme(), "rtsp" | "rtsps") {
        bail!(
            "{}: only rtsp:// and rtsps:// streams can be tested",
            url.scheme()
        );
    }
    let (clean, inline) = split_inline_credentials(url);
    let camera = CameraConfig {
        id: CameraId::new(),
        name: "doctor".to_string(),
        url: clean,
        substream_url: None,
        username: None,
        password_env: None,
        password: None,
        onvif_url: None,
        onvif_events: false,
        motion_source: falcon_core::MotionSource::Luma,
        onvif_motion_hold_seconds: 5.0,
        onvif_max_alarm_seconds: 300.0,
        transport,
        segment_duration_seconds: 2.0,
        llhls: false,
        part_duration_seconds: 0.5,
        recording: falcon_core::RecordingSettings::default(),
        motion_sensitivity: 0.02,
        motion_luma_threshold: 12,
        motion_cooldown_seconds: 10.0,
        zones: Vec::new(),
        masks: Vec::new(),
        detection_enabled: false,
        face_enabled: false,
    };
    let mut ingest = RetinaCameraIngest::new(camera.id, &camera);
    if let Some((user, password)) = credentials.cloned().or(inline) {
        ingest = ingest.with_inline_credentials(user, password);
    }
    Ok(Arc::new(ingest))
}

/// The credentials ONVIF signs in with: those the main stream uses, the
/// explicit `--user`/`--password-env` pair over `main`'s inline
/// `user:pass@`; a camera serves RTSP and ONVIF under one account.
fn onvif_credentials(explicit: Option<&(String, String)>, main: &Url) -> Option<(String, String)> {
    explicit
        .cloned()
        .or_else(|| split_inline_credentials(main).1)
}

/// Move `user:pass@` out of a URL, percent-decoded: the URL holds them
/// encoded, the camera expects them as typed.
fn split_inline_credentials(url: &Url) -> (Url, Option<(String, String)>) {
    if url.username().is_empty() && url.password().is_none() {
        return (url.clone(), None);
    }
    // Encoded bytes that are not UTF-8 are passed on as written.
    let decode = |raw: &str| redact::percent_decode(raw).unwrap_or_else(|_| raw.to_string());
    let credentials = Some((
        decode(url.username()),
        decode(url.password().unwrap_or_default()),
    ));
    let mut clean = url.clone();
    // Cannot fail for a URL with a host, which every rtsp:// URL has.
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    (clean, credentials)
}

/// `http://{host}/onvif/device_service`, the conventional device service.
fn derive_onvif_endpoint(camera_url: &Url) -> Option<Url> {
    let host = camera_url.host_str()?;
    Url::parse(&format!("http://{host}/onvif/device_service")).ok()
}

/// The report as pretty JSON, to stdout (flushed: an exit may follow at
/// once) or to `output`.
fn emit(report: &CameraReport, output: Option<&Path>) -> Result<()> {
    let mut json = serde_json::to_string_pretty(report)?;
    json.push('\n');
    match output {
        Some(path) => std::fs::write(path, json)
            .wrap_err_with(|| format!("cannot write the report to {}", path.display()))?,
        None => {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(json.as_bytes())?;
            stdout.flush()?;
        }
    }
    Ok(())
}
