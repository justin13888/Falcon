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

fn slack_ms() -> i64 {
    PRUNE_SLACK.as_millis() as i64
}

/// The wall clock steps back by more than the slack: a window opened on the
/// stepped clock must still match the frames that arrive inside it, for
/// each kind of window the gates open.
#[test]
fn a_backward_clock_step_past_the_slack_keeps_new_windows() {
    let step = 2 * slack_ms();
    let kinds: [(&str, fn(&mut ArrivalWindows, i64)); 2] = [
        ("audio force-open", |w, at| {
            w.add(at_ms(at), at_ms(at + 5_000))
        }),
        ("ONVIF stop + cooldown", |w, at| {
            w.open(at_ms(at));
            w.close(at_ms(at + 1_000), at_ms(at + 6_000));
        }),
    ];
    for (kind, open) in kinds {
        let mut w = ArrivalWindows::default();
        assert!(!w.contains(at_ms(0)));
        let stepped = -step;
        open(&mut w, stepped);
        assert!(
            w.contains(at_ms(stepped + 2_000)),
            "{kind}: a frame inside a window opened after the step records"
        );
    }
}

/// The same step while the recorder lags: the window is opened on the
/// stepped clock while the recorder is still deciding frames from before
/// the step, and must survive those until it reaches the frames inside it.
#[test]
fn a_backward_clock_step_keeps_new_windows_for_a_lagging_recorder() {
    let step = 2 * slack_ms();
    let mut w = ArrivalWindows::default();
    assert!(!w.contains(at_ms(0)));
    w.add(at_ms(-step), at_ms(-step + 5_000));
    // Frames that arrived before the step, still being decided.
    assert!(!w.contains(at_ms(1_000)));
    assert!(!w.contains(at_ms(2_000)));
    assert!(
        w.contains(at_ms(-step + 2_000)),
        "the frame inside the window, reached after the backlog, records"
    );
    assert!(
        !w.contains(at_ms(-step + 5_000)),
        "and the window still ends"
    );
}

/// A forward step prunes what the recorder has passed and nothing it has
/// not: windows opened on the stepped clock match as before.
#[test]
fn a_forward_clock_step_keeps_matching() {
    let step = 2 * slack_ms();
    let mut w = ArrivalWindows::default();
    w.add(at_ms(0), at_ms(5_000));
    assert!(w.contains(at_ms(1_000)));
    w.add(at_ms(step), at_ms(step + 5_000));
    assert!(w.contains(at_ms(2_000)), "the backlog before the step");
    assert!(w.contains(at_ms(step + 1_000)));
    assert_eq!(w.len(), 1, "the passed window is pruned");
    assert!(!w.contains(at_ms(step + 5_000)));
}

proptest! {
    /// The wall clock steps either way between runs of frames. Each run
    /// opens windows at its own clock and decides frames in arrival order:
    /// every frame inside a window its run opened records, and no frame
    /// outside every window ever opened does.
    #[test]
    fn windows_survive_clock_steps_either_way(
        runs in prop::collection::vec(
            (
                -600_000i64..600_000,
                prop::collection::vec((any::<bool>(), 0i64..10_000, 1i64..20_000), 1..20),
            ),
            1..6,
        ),
    ) {
        let mut w = ArrivalWindows::default();
        let mut all = Vec::new();
        let mut clock = 0i64;
        for (jump, ops) in runs {
            clock += jump;
            let mut run = Vec::new();
            for (is_window, advance, len) in ops {
                clock += advance;
                if is_window {
                    w.add(at_ms(clock), at_ms(clock + len));
                    run.push((clock, clock + len));
                    all.push((clock, clock + len));
                } else {
                    let inside = |ws: &[(i64, i64)]| ws.iter().any(|&(s, e)| s <= clock && clock < e);
                    let got = w.contains(at_ms(clock));
                    if all.len() <= MAX_WINDOWS {
                        prop_assert!(got || !inside(&run), "frame at {}ms inside its run's window was skipped", clock);
                        prop_assert!(!got || inside(&all), "frame at {}ms outside every window recorded", clock);
                    }
                }
            }
        }
    }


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
