//! `falcon camera-test`: probe one camera and emit a
//! `falcon-camera-report/v1` document (server/runtime.md,
//! operations/camera-compatibility.md).
//!
//! The subcommand is a thin driver: `falcon_ingest`'s probe API owns the
//! observations, `report` owns the document and the serial hashing,
//! `verify` owns `--verify`. Exit codes (server/runtime.md): `0` full
//! report, `1` usage/configuration error, `2` RTSP probe failed (no
//! report), `3` RTSP succeeded but ONVIF failed or was skipped — a partial
//! report is still emitted.

// CLI diagnostics go to stderr by design; stdout is reserved for the JSON
// report (server/runtime.md A3).
#![allow(clippy::print_stderr)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, WrapErr as _, bail};
use falcon_core::{CameraConfig, CameraId, ConfigImport, FalconConfig, RtspTransport};
use falcon_ingest::{CameraIngest, OnvifClient, RetinaCameraIngest};
use falcon_ingest::{probe_onvif, probe_stream};
use tracing::warn;
use url::Url;

use crate::args::CameraTestArgs;

mod report;
mod verify;

#[cfg(test)]
mod tests;

use report::{CameraReport, OnvifOutcome, build_report};

/// Exit status for a failed RTSP probe — no report was produced.
const RTSP_PROBE_FAILED: i32 = 2;
/// Exit status when RTSP succeeded but ONVIF failed or was skipped — a
/// partial report **was** emitted (server/runtime.md: the operator gets
/// the data, the wrapper script sees the degradation).
const ONVIF_MISSING: i32 = 3;

/// Cap on the per-request ONVIF timeout: one SOAP call never eats the
/// whole probe budget.
const ONVIF_REQUEST_TIMEOUT_CAP: Duration = Duration::from_secs(10);

pub fn run(config_path: Option<PathBuf>, args: CameraTestArgs) -> Result<()> {
    if let Some(path) = &args.verify {
        return run_verify(path);
    }
    run_probe(config_path, args)
}

/// `--verify`: validate an existing report. Schema exactness is enforced by
/// the deserializer (`deny_unknown_fields` — anti-fraud rule 1), the
/// consistency rules by [`verify::check`].
fn run_verify(path: &Path) -> Result<()> {
    let raw = std::fs::read_to_string(path)
        .wrap_err_with(|| format!("cannot read report {}", path.display()))?;
    let parsed: CameraReport = serde_json::from_str(&raw).wrap_err(
        "not a falcon-camera-report/v1 document (unknown or missing fields are \
         rejected: reports must come from an actual camera-test run)",
    )?;
    let violations = verify::check(&parsed);
    if violations.is_empty() {
        println!("report OK ({})", parsed.schema);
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

fn run_probe(config_path: Option<PathBuf>, args: CameraTestArgs) -> Result<()> {
    // The probe builds no server, auth, or storage stack, and the documented
    // environment is a laptop on the camera's VLAN (server/runtime.md A4).
    // Cameras live in a server's database (adr/0044), so `--camera` reads
    // its camera, with the file's `[ingest]` tuning, from an import file
    // (`falcon config import` format) named by `--config`; `--url` needs no
    // file at all.
    let import = match (&args.camera, &config_path) {
        (Some(_), Some(path)) => ConfigImport::load(path)?,
        (Some(_), None) => bail!(
            "--camera reads the camera from a configuration import file; name it with --config"
        ),
        (None, _) => ConfigImport::default(),
    };
    let ingest = import.ingest.clone().unwrap_or_default();
    // Logs go to stderr: stdout is reserved for the JSON report so it can
    // be piped or redirected without filtering (server/runtime.md A3).
    let log_filter = FalconConfig::load(None)
        .map(|cfg| cfg.observability.log_filter)
        .unwrap_or_else(|_| FalconConfig::default().observability.log_filter);
    let _guard = falcon_core::init_minimal_stderr(&log_filter)?;

    let target = resolve_target(&import, &args)?;
    let deadline = Duration::from_secs(args.timeout.max(1));

    let ingest: Arc<dyn CameraIngest> = match &target.inline_credentials {
        Some((username, password)) => Arc::new(
            RetinaCameraIngest::new(target.camera.id, &target.camera)
                .with_ingest_config(ingest.clone())
                .with_inline_credentials(username.clone(), password.clone()),
        ),
        // The probe never demuxes audio: it reports the video stream's
        // properties, and audio capture is opt-in for legal reasons
        // (cv/audio.md D7).
        None => falcon_ingest::build_camera_ingest(&target.camera, &ingest, false)
            .map_err(|err| eyre::eyre!("{err}"))?,
    };

    // Current-thread runtime, like `migrate` and `healthcheck`
    // (server/runtime.md D2): one sequential probe of one camera.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let outcome = runtime.block_on(async {
        let stream = match probe_stream(ingest.as_ref(), deadline).await {
            Ok(observation) => observation,
            Err(err) => return ProbeEnd::RtspFailed(err.to_string()),
        };
        let onvif = if args.no_onvif {
            OnvifOutcome::Skipped
        } else {
            probe_onvif_outcome(&target, deadline).await
        };
        ProbeEnd::Report(Box::new(stream), onvif)
    });

    let (stream, onvif) = match outcome {
        ProbeEnd::RtspFailed(err) => {
            eprintln!("camera-test: rtsp probe failed: {err}");
            std::process::exit(RTSP_PROBE_FAILED);
        }
        ProbeEnd::Report(stream, onvif) => (stream, onvif),
    };

    let report = build_report(
        &stream,
        target.transport,
        &onvif,
        args.redact_effective(),
        env!("CARGO_PKG_VERSION"),
        jiff::Timestamp::now(),
    );
    emit(&report, args.output.as_deref())?;

    if onvif.is_probed() {
        Ok(())
    } else {
        std::process::exit(ONVIF_MISSING);
    }
}

/// How the async half ended.
enum ProbeEnd {
    RtspFailed(String),
    Report(Box<falcon_ingest::StreamObservation>, OnvifOutcome),
}

/// The resolved probe target: a camera config for the ingest factory plus
/// the credential and endpoint details the flags decided.
struct ProbeTarget {
    camera: CameraConfig,
    /// Credentials that arrived inline in `--url` (stripped from the URL —
    /// retina refuses userinfo, and the report must never carry it).
    inline_credentials: Option<(String, String)>,
    /// The transport the probe will actually use — the report's
    /// `stream.transport`.
    transport: RtspTransport,
    /// ONVIF device-service endpoint (explicit `--onvif` or derived from
    /// the RTSP host); `None` when underivable.
    onvif_endpoint: Option<Url>,
    /// ONVIF credentials as `(username, password_env)` — explicit
    /// `--onvif-user`/`--onvif-password-env`, else the camera's own
    /// config pair (ONVIF and RTSP credentials are configured identically,
    /// stream/onvif.md D3).
    onvif_credentials: Option<(String, String)>,
}

/// Resolve `--url` / `--camera` into a [`ProbeTarget`], a `--camera`
/// label from `import`'s cameras. Usage errors — neither flag, an unknown
/// label, an unsupported scheme — are `Err` (exit 1).
fn resolve_target(import: &ConfigImport, args: &CameraTestArgs) -> Result<ProbeTarget> {
    let (camera, inline_credentials, transport) = match (&args.url, &args.camera) {
        (Some(url), None) => {
            let (clean_url, inline) = split_inline_credentials(url);
            let transport = RtspTransport::from(args.transport);
            let camera = CameraConfig {
                id: CameraId::new(),
                name: "camera-test".to_string(),
                url: clean_url,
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
                retention_days: 0,
                motion_gating: false,
                motion_sensitivity: 0.02,
                motion_luma_threshold: 12,
                motion_cooldown_seconds: 10.0,
                zones: Vec::new(),
                masks: Vec::new(),
                detection_enabled: false,
                face_enabled: false,
            };
            (camera, inline, transport)
        }
        (None, Some(label)) => {
            let camera = import.cameras.get(label).cloned().ok_or_else(|| {
                let known: Vec<&str> = import.cameras.keys().map(String::as_str).collect();
                eyre::eyre!("no camera {label:?} in the import file (known: {known:?})")
            })?;
            let transport = camera.transport;
            (camera, None, transport)
        }
        (None, None) => bail!("one of --url or --camera is required"),
        (Some(_), Some(_)) => unreachable!("clap conflicts_with prevents --url with --camera"),
    };

    let onvif_endpoint = match &args.onvif {
        Some(url) => Some(url.clone()),
        None => derive_onvif_endpoint(&camera.url),
    };
    let onvif_credentials = match (&args.onvif_user, &args.onvif_password_env) {
        (Some(user), Some(env)) => Some((user.clone(), env.clone())),
        _ => camera.username.clone().zip(camera.password_env.clone()),
    };

    Ok(ProbeTarget {
        camera,
        inline_credentials,
        transport,
        onvif_endpoint,
        onvif_credentials,
    })
}

/// Strip `user:pass@` out of an RTSP URL, returning the cleaned URL and the
/// credentials. retina rejects userinfo in the URL, and nothing
/// site-identifying may survive into the report.
fn split_inline_credentials(url: &Url) -> (Url, Option<(String, String)>) {
    if url.username().is_empty() && url.password().is_none() {
        return (url.clone(), None);
    }
    let credentials = Some((
        url.username().to_string(),
        url.password().unwrap_or_default().to_string(),
    ));
    let mut clean = url.clone();
    // Cannot fail for URLs with a host, which any rtsp:// URL has.
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    (clean, credentials)
}

/// Derive the conventional device-service URL from the camera's host
/// (`http://{host}/onvif/device_service`, server/runtime.md). `None` when
/// the URL has no host (e.g. `synthetic://`).
fn derive_onvif_endpoint(camera_url: &Url) -> Option<Url> {
    let host = camera_url.host_str()?;
    Url::parse(&format!("http://{host}/onvif/device_service")).ok()
}

/// Run the ONVIF probe, mapping every failure to
/// [`OnvifOutcome::Unreachable`] — the report stays emittable either way.
async fn probe_onvif_outcome(target: &ProbeTarget, deadline: Duration) -> OnvifOutcome {
    let Some(endpoint) = target.onvif_endpoint.clone() else {
        warn!("no ONVIF endpoint could be derived from the camera URL; pass --onvif");
        return OnvifOutcome::Unreachable;
    };
    let mut client =
        OnvifClient::new(endpoint).with_timeout(deadline.min(ONVIF_REQUEST_TIMEOUT_CAP));
    if let Some((username, password_env)) = &target.onvif_credentials {
        client = client.with_credentials(username.clone(), password_env.clone());
    }
    match probe_onvif(&mut client).await {
        Ok(observation) => OnvifOutcome::Probed(Box::new(observation)),
        Err(err) => {
            warn!(error = %err, "onvif probe failed; emitting an RTSP-only report");
            OnvifOutcome::Unreachable
        }
    }
}

/// Print the report as pretty JSON to stdout (flushed — exit code 3 may
/// follow immediately) or write it to `--output`.
fn emit(report: &CameraReport, output: Option<&Path>) -> Result<()> {
    let mut json = serde_json::to_string_pretty(report)?;
    json.push('\n');
    match output {
        Some(path) => std::fs::write(path, json)
            .wrap_err_with(|| format!("cannot write report to {}", path.display()))?,
        None => {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(json.as_bytes())?;
            stdout.flush()?;
        }
    }
    Ok(())
}
