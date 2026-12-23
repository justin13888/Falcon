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
    w.close(at_ms(3_000), at_ms(8_000), Duration::from_secs(3));
    assert!(w.contains(at_ms(7_999)));
    assert!(!w.contains(at_ms(8_000)), "the end is exclusive");
}

#[test]
fn a_lone_close_adds_its_cooldown() {
    let mut w = ArrivalWindows::default();
    w.close(at_ms(0), at_ms(5_000), Duration::ZERO);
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
            w.close(at_ms(at + 1_000), at_ms(at + 6_000), Duration::from_secs(1));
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

/// A frame from just before a backward step, decided after the first frame
/// from after it (a camera's interleaved audio), must not raise the horizon
/// back over the windows opened on the stepped clock.
#[test]
fn a_straggler_from_before_a_step_keeps_the_new_windows() {
    let step = 2 * slack_ms();
    let mut w = ArrivalWindows::default();
    assert!(!w.contains(at_ms(0)));
    w.add(at_ms(-step), at_ms(-step + 5_000));
    assert!(
        w.contains(at_ms(-step + 1_000)),
        "the first frame after the step"
    );
    assert!(!w.contains(at_ms(-10)), "a straggler from before it");
    assert!(
        w.contains(at_ms(-step + 2_000)),
        "the window opened after the step still matches"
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

/// One step of the ONVIF edge model below.
#[derive(Debug, Clone)]
enum Edge {
    /// A frame reaches ingest and queues for the recorder.
    Frame,
    Start,
    Stop,
    /// The wall clock steps by this many ms, either way.
    Step(i64),
    /// The recorder decides this many queued frames, oldest first.
    Decide(usize),
}

fn edge() -> impl Strategy<Value = (Edge, i64)> {
    (
        prop_oneof![
            4 => Just(Edge::Frame),
            1 => Just(Edge::Start),
            1 => Just(Edge::Stop),
            2 => (0usize..8).prop_map(Edge::Decide),
        ],
        0i64..3_000,
    )
}

const COOLDOWN_MS: i64 = 5_000;

/// Drive the windows the way `OnvifMotionGate` does — start edges open,
/// stop edges close with how long the motion lasted on a monotonic clock —
/// while the wall clock that stamps edges and frames steps either way and
/// the recorder decides queued frames whenever it gets to them. Returns,
/// per decided frame in decision order, whether it arrived during motion
/// or its cooldown and whether it recorded, and whether the clock ever
/// stepped.
fn drive_edges(edges: &[(Edge, i64)]) -> (Vec<(bool, bool)>, bool, usize) {
    let mut w = ArrivalWindows::default();
    let (mut mono, mut offset) = (0i64, 0i64);
    let mut opened: Option<i64> = None;
    let mut cool_until = i64::MIN;
    let mut queue = std::collections::VecDeque::new();
    let mut decided = Vec::new();
    let mut stepped = false;
    let mut edges_seen = 0;
    // As the gate decides: the open motion re-placed on the clock as it
    // reads now, then the frame looked up.
    let mut decide = |w: &mut ArrivalWindows,
                      queue: &mut std::collections::VecDeque<(i64, bool)>,
                      now: Option<(i64, i64)>,
                      n: usize| {
        for (wall, truth) in queue.drain(..n.min(queue.len())) {
            if let Some((now, age)) = now {
                w.observe(at_ms(now), Duration::from_millis(age.unsigned_abs()));
            }
            decided.push((truth, w.contains(at_ms(wall))));
        }
    };
    for (edge, advance) in edges {
        // An edge is stamped strictly after the frames queued before it:
        // one stamped at the same instant counts as inside its window.
        mono += advance + i64::from(matches!(edge, Edge::Start | Edge::Stop));
        let wall = mono + offset;
        match *edge {
            Edge::Frame => queue.push_back((wall, opened.is_some() || mono < cool_until)),
            Edge::Start => {
                edges_seen += 1;
                opened.get_or_insert(mono);
                w.open(at_ms(wall));
            }
            Edge::Stop => {
                edges_seen += 1;
                let lasted = opened.take().map_or(0, |o| mono - o);
                cool_until = mono + COOLDOWN_MS;
                w.close(
                    at_ms(wall),
                    at_ms(wall + COOLDOWN_MS),
                    Duration::from_millis(lasted.unsigned_abs()),
                );
            }
            Edge::Step(by) => {
                // The recorder decides a frame every frame interval, however
                // far behind: the gate reads the clock between two steps.
                if let Some(o) = opened {
                    w.observe(
                        at_ms(wall),
                        Duration::from_millis((mono - o).unsigned_abs()),
                    );
                }
                stepped |= by != 0;
                offset += by;
                // A cooldown already running is a closed window on the
                // clock that stepped: what is left of it is lost, at most
                // one cooldown (an accepted limit).
                cool_until = i64::MIN;
            }
            Edge::Decide(n) => decide(&mut w, &mut queue, opened.map(|o| (wall, mono - o)), n),
        }
    }
    let n = queue.len();
    decide(
        &mut w,
        &mut queue,
        opened.map(|o| (mono + offset, mono - o)),
        n,
    );
    (decided, stepped, edges_seen)
}

/// #110 review D2: motion opened before a backward step and closed after
/// it, by more than the motion plus the cooldown, with a recorder that
/// decides nothing until after the close.
#[test]
fn a_backward_step_inside_motion_keeps_every_frame_for_a_lagging_recorder() {
    let edges = [
        (Edge::Start, 0),
        (Edge::Frame, 1_000),
        (Edge::Step(-600_000), 1_000),
        (Edge::Frame, 1_000),
        (Edge::Stop, 1_000),
        (Edge::Frame, 1_000),
    ];
    let (decided, _, _) = drive_edges(&edges);
    assert_eq!(decided, vec![(true, true); 3]);
}

proptest! {
    /// Start and stop edges, a recorder that lags by any amount, and a
    /// wall-clock step either way anywhere among them (before, inside, or
    /// after motion, while frames are queued): every frame that arrived
    /// during motion or its cooldown records. While the clock never steps
    /// and the edges fit under the cap, the windows are exact. One step per
    /// case: a clock steps rarely, and two inside one recorder lag are
    /// best-effort.
    #[test]
    fn edges_across_clock_steps_record_every_frame_of_motion(
        mut edges in prop::collection::vec(edge(), 1..60),
        step in prop::option::of((any::<prop::sample::Index>(), -300_000i64..300_000)),
    ) {
        if let Some((at, by)) = step {
            let at = at.index(edges.len() + 1);
            edges.insert(at, (Edge::Step(by), 0));
        }
        let (decided, stepped, edges_seen) = drive_edges(&edges);
        for (i, &(truth, got)) in decided.iter().enumerate() {
            prop_assert!(got || !truth, "frame {} arrived during motion and was skipped", i);
            if !stepped && edges_seen <= MAX_WINDOWS {
                prop_assert_eq!(got, truth, "frame {} without a clock step", i);
            }
        }
    }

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
