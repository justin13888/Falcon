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
//!
//! [`run`] is the command line's run and [`check`] the server's, for a
//! camera about to be added (adr/0078). Both go through [`plan`].

// Diagnostics go to stderr; stdout is the report.
#![allow(clippy::print_stderr)]

use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, WrapErr as _, bail};
use falcon_core::RtspTransport;
use falcon_ingest::probe_stream;
use falcon_media::VideoCodec;
use falcon_vision::{BatchDetector, ModelStore, OrtYoloDetector, YoloConfig, ensure_ort_runtime};

use crate::args::{DoctorArgs, VerifyArgs};

mod analysis;
mod bitstream;
mod demux;
mod observe;
mod onvif;
mod planning;
mod record;
mod redact;
mod report;
mod source;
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
use planning::target;
pub use planning::{DetectorPlan, DoctorPlan, OnvifTarget, Target, Timing, plan};
pub use redact::{REDACTED, Redactor, serial_hash};
pub use report::{
    AnalysisBlock, CameraReport, CheckBlock, DeviceBlock, InferenceBlock, OnvifBlock, RecordBlock,
    SCHEMA, SnapshotBlock, StreamBlock, StreamUrls, build_report,
};
pub use source::rtsp_ingest;
pub use verdict::{Assessment, Check, CheckId, Status, Verdict, analysis_source, assess};
pub use verify::check as verify_report;

/// Exit status of a run whose verdict is `fail`; the report was written.
pub const EXIT_FAIL: i32 = 2;
/// Exit status of a run whose verdict is `warn`; the report was written.
pub const EXIT_WARN: i32 = 3;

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

/// Test `target` and report on it: the same stages, checks and redaction as
/// `falcon camera doctor`, for a caller that is already running, such as
/// the server. Dropping the future stops the run and removes what it
/// recorded.
///
/// # Errors
///
/// As [`plan`], or when no temporary directory can be made. A camera that
/// fails its checks is a report, not an error.
pub async fn check(target: &Target, timing: Timing) -> Result<CameraReport> {
    let scratch = scratch_dir()?;
    let (plan, redactor) = plan(target, timing, scratch.path())?;
    let obs = diagnose(plan).await;
    let urls = StreamUrls {
        main: target.main.clone(),
        sub: target.sub.clone(),
        transport: target.transport,
    };
    Ok(report_on(&obs, &urls, &redactor))
}

/// The directory the record stage fills, removed when dropped.
fn scratch_dir() -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("falcon-doctor-")
        .tempdir()
        .wrap_err("cannot create a temporary directory for the record stage")
}

/// Judge `obs` and write it up as of now.
fn report_on(obs: &Observations, urls: &StreamUrls, redactor: &Redactor) -> CameraReport {
    build_report(
        obs,
        &assess(obs),
        urls,
        redactor,
        env!("CARGO_PKG_VERSION"),
        jiff::Timestamp::now(),
    )
}

/// `falcon camera doctor`.
pub fn run(args: DoctorArgs) -> Result<()> {
    let _guard = falcon_core::init_minimal_stderr("warn")?;
    let scratch = scratch_dir()?;
    let (plan, redactor) = prepare(&args, scratch.path())?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let obs = runtime.block_on(diagnose(plan));
    drop(runtime);
    drop(scratch);

    let urls = StreamUrls {
        main: args.url.clone(),
        sub: args.sub_url.clone(),
        transport: RtspTransport::from(args.transport),
    };
    let report = report_on(&obs, &urls, &redactor);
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

/// The plan [`run`] diagnoses for `args`: [`plan`] with the command line's
/// model and still. Reads the `--password-env` variable.
pub fn prepare(args: &DoctorArgs, scratch: &Path) -> Result<(DoctorPlan, Redactor)> {
    let timing = Timing {
        probe: Duration::from_secs(args.timeout.max(1)),
        record: Duration::from_secs(args.record_seconds),
        analysis: Duration::from_secs(args.analysis_seconds.max(1)),
        events: Duration::from_secs(args.events_seconds.max(1)),
    };
    let (mut plan, redactor) = plan(&target(args)?, timing, scratch)?;
    if let Some(model) = &args.model {
        plan.detector = DetectorPlan::Model(model.clone());
    }
    plan.snapshot.clone_from(&args.snapshot);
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
