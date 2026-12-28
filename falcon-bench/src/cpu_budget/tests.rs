use super::*;

fn at(seconds: i64) -> jiff::Timestamp {
    jiff::Timestamp::from_second(1_700_000_000 + seconds).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

#[test]
fn back_to_back_segments_have_no_gaps() {
    let mut spans = vec![
        Span {
            start: at(4),
            seconds: 2.0,
        },
        Span {
            start: at(0),
            seconds: 2.0,
        },
        Span {
            start: at(2),
            seconds: 2.0,
        },
    ];
    assert!(gaps(&mut spans, GAP_TOLERANCE_SECONDS).is_empty());
}

#[test]
fn a_missing_segment_is_one_gap() {
    let mut spans = vec![
        Span {
            start: at(0),
            seconds: 2.0,
        },
        Span {
            start: at(4),
            seconds: 2.0,
        },
    ];
    assert_eq!(gaps(&mut spans, GAP_TOLERANCE_SECONDS), vec![2.0]);
}

#[test]
fn summary_quantiles_take_the_worst_label_set() {
    let exposition = "\
# TYPE falcon_vision_analysis_lag_seconds summary
falcon_vision_analysis_lag_seconds{quantile=\"0.5\"} 0.2
falcon_vision_analysis_lag_seconds{quantile=\"0.95\"} 0.8
falcon_vision_analysis_lag_seconds{camera=\"b\",quantile=\"0.95\"} 1.4
falcon_vision_analysis_lag_seconds_sum 10
";
    assert_eq!(
        summary_quantile(exposition, "falcon_vision_analysis_lag_seconds", "0.95"),
        Some(1.4)
    );
    assert_eq!(summary_quantile(exposition, "absent", "0.95"), None);
}

/// One shedding camera among eight is seen, and an absent gauge is not 0.
#[test]
fn a_gauge_reads_its_largest_series() {
    let exposition = "\
# TYPE falcon_vision_analysis_shed_steps gauge
falcon_vision_analysis_shed_steps{camera=\"a\"} 0
falcon_vision_analysis_shed_steps{camera=\"b\"} 2
falcon_vision_analysis_shed_steps{camera=\"c\"} 0
";
    assert_eq!(gauge_max(exposition, SHED_STEPS), Some(2.0));
    assert_eq!(gauge_max("", SHED_STEPS), None);
}

fn passing() -> Measured {
    Measured {
        cpu_fraction: 0.5,
        lag_p95_seconds: Some(0.6),
        gaps: 0,
        cameras_recording: CAMERAS,
        keyframes_missing: 0,
        frames_dropped: 0.0,
        frames_analysed: 1_000.0,
        shed_steps: Some(0.0),
    }
}

#[test]
fn a_run_within_budget_passes() {
    assert!(violations(&passing(), 70.0).is_empty());
}

/// Each budget fails on its own, and a run that analysed nothing can never
/// pass for want of lag samples.
#[test]
fn each_budget_is_enforced() {
    let cases: Vec<Measured> = vec![
        Measured {
            cpu_fraction: 0.71,
            ..passing()
        },
        Measured {
            lag_p95_seconds: Some(2.0),
            ..passing()
        },
        Measured {
            lag_p95_seconds: None,
            ..passing()
        },
        Measured {
            frames_analysed: 0.0,
            ..passing()
        },
        Measured {
            gaps: 1,
            ..passing()
        },
        Measured {
            cameras_recording: CAMERAS - 1,
            ..passing()
        },
        Measured {
            keyframes_missing: 1,
            ..passing()
        },
        Measured {
            frames_dropped: 1.0,
            ..passing()
        },
        // Cheap and prompt, because it analyses fewer frames than configured.
        Measured {
            cpu_fraction: 0.2,
            lag_p95_seconds: Some(0.3),
            shed_steps: Some(1.0),
            ..passing()
        },
        Measured {
            shed_steps: None,
            ..passing()
        },
    ];
    for case in cases {
        assert!(!violations(&case, 70.0).is_empty(), "{case:?} passed");
    }
}

fn span(seconds: f64) -> Span {
    Span {
        start: at(0),
        seconds,
    }
}

/// One segment per GOP is a recorder that saw every keyframe; a segment
/// two GOPs long is one keyframe that never reached it, and timestamp
/// jitter or the short final segment counts as none.
#[test]
fn a_segment_spanning_extra_gops_counts_missing_keyframes() {
    let whole = [span(2.0), span(2.0), span(1.98), span(2.03), span(0.7)];
    assert_eq!(missing_keyframes(&whole, GOP_SECONDS), 0);
    assert_eq!(missing_keyframes(&[span(2.0), span(4.0)], GOP_SECONDS), 1);
    assert_eq!(missing_keyframes(&[span(6.01)], GOP_SECONDS), 2);
}

/// Without a quota falcon has its four pinned cores; a quota below them is
/// the capacity, and one above them is capped by the pinning.
#[test]
fn capacity_is_the_pinned_cores_or_the_quota() {
    assert!((capacity_cores(None) - 4.0).abs() < f64::EPSILON);
    assert!((capacity_cores(Some(250)) - 2.5).abs() < f64::EPSILON);
    assert!((capacity_cores(Some(800)) - 4.0).abs() < f64::EPSILON);
}

/// The quota wraps the pinning in a transient scope; both exec in place.
#[test]
fn a_quota_runs_falcon_in_a_cpu_limited_scope() {
    assert_eq!(pinned_command("0-3", None), ["taskset", "-c", "0-3"]);
    assert_eq!(
        pinned_command("0-3", Some(250)),
        [
            "systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "-p",
            "CPUQuota=250%",
            "taskset",
            "-c",
            "0-3"
        ]
    );
}

/// The gate needs a model: each way of not naming one is an error that says
/// which.
#[test]
fn a_model_that_is_not_a_file_is_refused() {
    for (raw, reason) in [
        (None, "unset"),
        (Some(""), "empty"),
        (Some("/no/such/yolo-model.onnx"), "is not a file"),
    ] {
        let refused = resolve_yolo_model(raw.map(OsString::from)).expect_err("no model");
        assert!(refused.contains(reason), "{raw:?}: {refused}");
    }
}

#[test]
fn a_model_file_resolves_to_its_path() {
    let file = tempfile::NamedTempFile::new().expect("temp model");
    assert_eq!(
        resolve_yolo_model(Some(file.path().as_os_str().to_owned())),
        Ok(file.path().to_path_buf())
    );
}

#[test]
fn only_four_cores_can_be_pinned_to() {
    for four in ["0-3", "16-19", "1,3,5,7", "0-1,8-9"] {
        assert_eq!(four_cpus(four).as_deref(), Ok(four));
    }
    for other in ["", "0-7", "3", "5-2", "a-d", "0-3:2"] {
        assert!(four_cpus(other).is_err(), "{other}");
    }
}

#[test]
fn a_slower_machine_can_be_given_a_higher_limit() {
    let busy = Measured {
        cpu_fraction: 0.75,
        ..passing()
    };
    assert_eq!(violations(&busy, 70.0).len(), 1);
    assert!(violations(&busy, 90.0).is_empty());
}
