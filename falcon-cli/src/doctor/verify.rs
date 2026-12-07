//! `falcon camera verify`: what can be checked about a submitted report
//! without the camera.
//!
//! Parsing already enforced the field set (`deny_unknown_fields`) and the
//! enum spellings. This adds the rules that span fields: the verdict
//! follows from the checks, every check appears once, nothing unredacted
//! survives, and the measured numbers agree with each other. Whether the
//! numbers came from a real device needs the device.

use std::collections::BTreeSet;

use super::redact::REDACTED;
use super::report::{CameraReport, SCHEMA, StreamBlock};
use super::verdict::{CheckId, Verdict};

/// Tolerance for `keyframe_interval_seconds == keyframe_interval_frames /
/// framerate`: one probe window's measurements wobble, a made-up pair
/// usually misses by far more.
const KF_CONSISTENCY_RELATIVE: f64 = 0.10;
const KF_CONSISTENCY_ABSOLUTE: f64 = 0.25;

/// Every rule `report` breaks; empty when it passes.
#[must_use]
pub fn check(report: &CameraReport) -> Vec<String> {
    let mut violations = Vec::new();

    if report.schema != SCHEMA {
        violations.push(format!(
            "schema: expected {SCHEMA:?}, got {:?}",
            report.schema
        ));
    }
    match report.recorded_at.parse::<jiff::Timestamp>() {
        Err(err) => violations.push(format!(
            "recorded_at: not RFC 3339 ({:?}): {err}",
            report.recorded_at
        )),
        Ok(at) if at > jiff::Timestamp::now() + jiff::SignedDuration::from_mins(5) => {
            violations.push(format!(
                "recorded_at: {:?} is in the future",
                report.recorded_at
            ));
        }
        Ok(_) => {}
    }

    check_checks(report, &mut violations);
    check_redaction(report, &mut violations);
    check_device(report, &mut violations);
    check_stream("main", &report.main, &mut violations);
    if let Some(sub) = &report.sub {
        check_stream("sub", sub, &mut violations);
    }
    violations
}

fn check_checks(report: &CameraReport, violations: &mut Vec<String>) {
    let ids: Vec<CheckId> = report.checks.iter().map(|c| c.id).collect();
    let unique: BTreeSet<CheckId> = ids.iter().copied().collect();
    if ids.len() != unique.len() {
        violations.push("checks: a check appears more than once".to_string());
    }
    let missing: Vec<CheckId> = CheckId::ALL
        .into_iter()
        .filter(|id| !unique.contains(id))
        .collect();
    if !missing.is_empty() {
        violations.push(format!("checks: missing {missing:?}"));
    }
    let derived = Verdict::of(report.checks.iter().map(|c| c.status));
    if derived != report.verdict {
        violations.push(format!(
            "verdict: {:?} does not follow from the checks, which give {derived:?}",
            report.verdict
        ));
    }
}

fn check_redaction(report: &CameraReport, violations: &mut Vec<String>) {
    let urls = std::iter::once(("main.url", Some(&report.main.url)))
        .chain(report.sub.iter().map(|s| ("sub.url", Some(&s.url))))
        .chain(std::iter::once((
            "onvif.device_service",
            report.onvif.device_service.as_ref(),
        )));
    for (field, url) in urls {
        if let Some(url) = url
            && !redacted_url(url)
        {
            violations.push(format!(
                "{field}: {url:?} is not redacted to scheme://{REDACTED}/path"
            ));
        }
    }
    if let Some(hash) = &report.device.serial_hash
        && !(hash.len() == 16
            && hash
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()))
    {
        violations.push(format!(
            "device.serial_hash: {hash:?} is not 16 lowercase hex characters; \
             a serial is never published"
        ));
    }
}

/// `scheme://<redacted>` followed by a path, a query marker or nothing.
fn redacted_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    !scheme.is_empty()
        && rest
            .strip_prefix(REDACTED)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/') || tail.starts_with('?'))
}

fn check_device(report: &CameraReport, violations: &mut Vec<String>) {
    let device = [
        ("manufacturer", report.device.manufacturer.is_some()),
        ("model", report.device.model.is_some()),
        ("firmware", report.device.firmware.is_some()),
        ("hardware_id", report.device.hardware_id.is_some()),
        ("serial_hash", report.device.serial_hash.is_some()),
    ];
    for (name, present) in device {
        if present != report.onvif.reachable {
            violations.push(format!(
                "device.{name}: {} although onvif.reachable is {}",
                if present { "populated" } else { "null" },
                report.onvif.reachable
            ));
        }
    }
    if !report.onvif.reachable
        && (report.onvif.device_service.is_some()
            || report.onvif.audio.is_some()
            || report.onvif.events.is_some()
            || !report.onvif.profiles.is_empty())
    {
        violations.push("onvif: fields populated although reachable is false".to_string());
    }
}

fn check_stream(name: &str, stream: &StreamBlock, violations: &mut Vec<String>) {
    if !stream.reachable && stream.codec.is_some() {
        violations.push(format!("{name}: measured although reachable is false"));
    }
    if stream.reachable && stream.codec.is_none() {
        violations.push(format!("{name}.codec: null although reachable is true"));
    }
    if let Some(codec) = &stream.codec
        && !matches!(codec.as_str(), "h264" | "h265")
    {
        violations.push(format!("{name}.codec: {codec:?} is not h264 or h265"));
    }
    if !matches!(stream.transport.as_str(), "tcp" | "udp") {
        violations.push(format!(
            "{name}.transport: {:?} is not tcp or udp",
            stream.transport
        ));
    }
    if let Some(sets) = &stream.parameter_sets
        && !matches!(sets.as_str(), "in_band" | "sdp_only" | "session_start")
    {
        violations.push(format!(
            "{name}.parameter_sets: {sets:?} is not a known placement"
        ));
    }
    if let (Some(frames), Some(seconds), Some(framerate)) = (
        stream.keyframe_interval_frames,
        stream.keyframe_interval_seconds,
        stream.framerate,
    ) && framerate > 0.0
    {
        let derived = f64::from(frames) / framerate;
        let tolerance = KF_CONSISTENCY_ABSOLUTE.max(seconds.abs() * KF_CONSISTENCY_RELATIVE);
        if (derived - seconds).abs() > tolerance {
            violations.push(format!(
                "{name}.keyframe_interval_seconds: {seconds} inconsistent with \
                 keyframe_interval_frames / framerate = {derived:.3}"
            ));
        }
    }
}
