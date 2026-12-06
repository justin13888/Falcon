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

fn passing() -> Measured {
    Measured {
        cpu_fraction: 0.5,
        lag_p95_seconds: Some(0.6),
        gaps: 0,
        cameras_recording: CAMERAS,
        keyframes_lagged: 0.0,
        frames_analysed: 1_000.0,
    }
}

#[test]
fn a_run_within_budget_passes() {
    assert!(violations(&passing()).is_empty());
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
            keyframes_lagged: 1.0,
            ..passing()
        },
    ];
    for case in cases {
        assert!(!violations(&case).is_empty(), "{case:?} passed");
    }
}
