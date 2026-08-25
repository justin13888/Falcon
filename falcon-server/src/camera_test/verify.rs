//! `camera-test --verify`: mechanical validation of a submitted
//! `falcon-camera-report/v1` document.
//!
//! Automates what a reviewer can check without hardware
//! (camera-compatibility.md): the schema/field contract (anti-fraud rule 1
//! is enforced upstream by `deny_unknown_fields` — a report that parses got
//! past it), the cross-field consistency rules (rule 4), and the
//! redaction/privacy invariants. What it cannot check is stated in the doc:
//! whether the bitstream fields corroborate a real device (rule 3) needs
//! the hardware.

use super::report::CameraReport;

/// Tolerance for `keyframe_interval_seconds == keyframe_interval_frames /
/// framerate`: measured quantities from one probe window legitimately
/// wobble; a fabricated report typically misses by far more.
const KF_CONSISTENCY_RELATIVE: f64 = 0.10;
const KF_CONSISTENCY_ABSOLUTE: f64 = 0.25;

/// Check `report` against everything verifiable offline. Returns the list
/// of violations — empty means the report passed.
pub(crate) fn check(report: &CameraReport) -> Vec<String> {
    let mut violations = Vec::new();

    if report.schema != super::report::SCHEMA {
        violations.push(format!(
            "schema: expected {:?}, got {:?}",
            super::report::SCHEMA,
            report.schema
        ));
    }

    match chrono::DateTime::parse_from_rfc3339(&report.recorded_at) {
        Err(err) => violations.push(format!(
            "recorded_at: not RFC 3339 ({:?}): {err}",
            report.recorded_at
        )),
        Ok(at) => {
            if at > chrono::Utc::now() + chrono::Duration::minutes(5) {
                violations.push(format!(
                    "recorded_at: {:?} is in the future",
                    report.recorded_at
                ));
            }
        }
    }

    check_enum(
        &mut violations,
        "stream.codec",
        &report.stream.codec,
        &["h264", "h265"],
    );
    check_enum(
        &mut violations,
        "stream.transport",
        &report.stream.transport,
        &["tcp", "udp"],
    );
    check_enum(
        &mut violations,
        "result.status",
        &report.result.status,
        &["ok", "degraded", "failed"],
    );
    if let Some(sets) = &report.stream.parameter_sets {
        check_enum(
            &mut violations,
            "stream.parameter_sets",
            sets,
            &["in_band", "sdp_only", "session_start"],
        );
    }

    // Privacy: the hash slot must hold a hash, never a cleartext serial.
    if let Some(hash) = &report.device.serial_hash
        && !(hash.len() == 16
            && hash
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()))
    {
        violations.push(format!(
            "device.serial_hash: {hash:?} is not 16 lowercase hex characters — \
             cleartext serials are never accepted"
        ));
    }

    // Privacy: no site-identifying host in the device-service field.
    if let Some(service) = &report.onvif.device_service
        && !service.contains("<redacted>")
    {
        violations.push(format!(
            "onvif.device_service: {service:?} is not redacted — submissions must not \
             identify a site (run without --no-redact)"
        ));
    }

    // Anti-fraud rule 2: the device block and the reachability flag must
    // agree. Reachable with holes, or unreachable with data, is fabrication
    // territory either way.
    let device_fields = [
        ("manufacturer", report.device.manufacturer.is_some()),
        ("model", report.device.model.is_some()),
        ("firmware", report.device.firmware.is_some()),
        ("hardware_id", report.device.hardware_id.is_some()),
        ("serial_hash", report.device.serial_hash.is_some()),
    ];
    if report.onvif.reachable {
        for (name, present) in device_fields {
            if !present {
                violations.push(format!(
                    "device.{name}: null although onvif.reachable is true — \
                     the CLI always emits ONVIF-read device fields"
                ));
            }
        }
    } else {
        for (name, present) in device_fields {
            if present {
                violations.push(format!(
                    "device.{name}: populated although onvif.reachable is false — \
                     the CLI cannot read device fields without ONVIF"
                ));
            }
        }
        if report.onvif.device_service.is_some()
            || report.onvif.ptz.is_some()
            || report.onvif.audio.is_some()
            || !report.onvif.profiles.is_empty()
        {
            violations
                .push("onvif: capability fields populated although reachable is false".to_string());
        }
    }

    // Anti-fraud rule 4: keyframe arithmetic must be internally consistent.
    if let (Some(frames), Some(seconds), Some(framerate)) = (
        report.stream.keyframe_interval_frames,
        report.stream.keyframe_interval_seconds,
        report.stream.framerate,
    ) && framerate > 0.0
    {
        let derived = f64::from(frames) / framerate;
        let tolerance = KF_CONSISTENCY_ABSOLUTE.max(seconds.abs() * KF_CONSISTENCY_RELATIVE);
        if (derived - seconds).abs() > tolerance {
            violations.push(format!(
                "keyframe_interval_seconds: {seconds} inconsistent with \
                 keyframe_interval_frames / framerate = {derived:.3}"
            ));
        }
    }

    // Anti-fraud rule 4: segments_written must be plausible for the
    // duration at the observed keyframe interval. Segments are at least
    // ~2 s (the recorder's target) and cut on keyframes; more cuts than the
    // window can hold is a fabrication tell.
    if let Some(kf_seconds) = report.stream.keyframe_interval_seconds
        && kf_seconds > 0.0
    {
        let min_segment = kf_seconds.clamp(2.0, 8.0);
        let max_segments = (report.result.duration_seconds as f64 / min_segment).floor() + 1.0;
        if f64::from(report.result.segments_written) > max_segments {
            violations.push(format!(
                "result.segments_written: {} implausible for {} s at a {kf_seconds} s \
                 keyframe interval (max ~{max_segments})",
                report.result.segments_written, report.result.duration_seconds
            ));
        }
    }

    violations
}

fn check_enum(violations: &mut Vec<String>, field: &str, value: &str, allowed: &[&str]) {
    if !allowed.contains(&value) {
        violations.push(format!("{field}: {value:?} is not one of {allowed:?}"));
    }
}
