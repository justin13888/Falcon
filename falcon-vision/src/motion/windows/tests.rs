#![allow(clippy::unwrap_used)]

use proptest::prelude::*;

use super::*;

fn t0() -> Timestamp {
    Timestamp::from_second(1_800_000_000).unwrap()
}

fn at_ms(ms: i64) -> Timestamp {
    t0() + SignedDuration::from_millis(ms)
}

#[test]
fn an_open_window_runs_from_its_start_until_closed() {
    let mut w = ArrivalWindows::default();
    w.open(at_ms(0));
    // A repeated start edge does not move the start.
    w.open(at_ms(2_000));
    assert!(!w.contains(at_ms(-1)));
    assert!(w.contains(at_ms(0)));
    assert!(w.contains(at_ms(600_000)), "unclosed motion records on");

    let mut w = ArrivalWindows::default();
    w.open(at_ms(0));
    w.close(at_ms(3_000), at_ms(8_000));
    assert!(w.contains(at_ms(7_999)));
    assert!(!w.contains(at_ms(8_000)), "the end is exclusive");
}

#[test]
fn a_lone_close_adds_its_cooldown() {
    let mut w = ArrivalWindows::default();
    w.close(at_ms(0), at_ms(5_000));
    assert!(!w.contains(at_ms(-1)));
    assert!(w.contains(at_ms(0)));
    assert!(!w.contains(at_ms(5_000)));
}

#[test]
fn an_empty_window_adds_nothing() {
    let mut w = ArrivalWindows::default();
    w.add(at_ms(0), at_ms(0));
    assert_eq!(w.len(), 0);
    assert!(!w.contains(at_ms(0)));
}

#[test]
fn a_window_too_long_to_represent_never_closes() {
    assert_eq!(
        after(Timestamp::MAX, Duration::from_secs(1)),
        Timestamp::MAX
    );
    assert_eq!(after(t0(), Duration::MAX), Timestamp::MAX);
    assert_eq!(after(t0(), Duration::from_secs(2)), at_ms(2_000));
}

/// A window is dropped only once the recorder is past it by the slack, and
/// an open one never is.
#[test]
fn windows_are_pruned_behind_the_newest_frame_decided() {
    let mut w = ArrivalWindows::default();
    w.add(at_ms(0), at_ms(1_000));
    let slack = PRUNE_SLACK.as_millis() as i64;
    w.open(at_ms(10 * slack));
    assert!(!w.contains(at_ms(999 + slack)));
    assert_eq!(
        w.len(),
        2,
        "a straggler inside the slack would still find it"
    );
    assert!(w.contains(at_ms(999)), "and it does");
    assert!(!w.contains(at_ms(1_000 + slack)));
    assert_eq!(w.len(), 1, "past the slack it can match no frame");
    assert!(w.contains(at_ms(0) + SignedDuration::from_hours(48)));
    assert_eq!(w.len(), 1, "an open window is kept however old");
}

proptest! {
    /// Against a naive union of every window: a frame decided in arrival
    /// order is matched exactly while the windows fit under the cap, and
    /// past it overflow only ever records more, never less.
    #[test]
    fn windows_match_the_naive_union_and_overflow_toward_recording(
        windows in prop::collection::vec((0i64..1_000_000, 0i64..60_000), 0..200),
        mut queries in prop::collection::vec(-10_000i64..1_100_000, 1..200),
    ) {
        let mut w = ArrivalWindows::default();
        for &(start, len) in &windows {
            w.add(at_ms(start), at_ms(start + len));
        }
        prop_assert!(w.len() <= MAX_WINDOWS);
        queries.sort_unstable();
        for q in queries {
            let naive = windows
                .iter()
                .any(|&(start, len)| start <= q && q < start + len);
            let got = w.contains(at_ms(q));
            if windows.len() <= MAX_WINDOWS {
                prop_assert_eq!(got, naive, "frame at {}ms", q);
            } else {
                prop_assert!(got || !naive, "frame at {}ms inside a window was skipped", q);
            }
        }
    }
}
