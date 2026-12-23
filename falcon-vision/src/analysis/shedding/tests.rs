#![allow(clippy::unwrap_used, clippy::float_cmp)]

use proptest::prelude::*;

use super::*;

const PROMPT: Duration = Duration::from_millis(100);
/// Between half the threshold and the threshold.
const SLOW: Duration = Duration::from_millis(700);
const LATE: Duration = Duration::from_secs(3);

/// A shedder and the clock its windows run on.
struct Rig {
    shedder: RateShedder,
    now: Instant,
}

impl Rig {
    fn new(fps: f32, config: SheddingConfig) -> Self {
        let now = Instant::now();
        let mut shedder = RateShedder::new(fps, config);
        assert!(!shedder.tick(now, None), "the first window only begins");
        Self { shedder, now }
    }

    /// One window with these results; whether the rate changed.
    fn window(&mut self, lags: &[Duration]) -> bool {
        for lag in lags {
            self.shedder.observe(*lag);
        }
        self.now += self.shedder.config.window;
        self.shedder.tick(self.now, None)
    }

    /// Windows of `lag` until the rate changes, at most `limit`.
    fn windows_to_change(&mut self, lag: Duration, limit: u32) -> Option<u32> {
        (1..=limit).find(|_| self.window(&[lag; 5]))
    }
}

/// Late results halve the rate a step at a time and stop at the floor;
/// prompt ones bring it back to exactly the configured rate.
#[test]
fn the_rate_steps_down_to_the_floor_and_back() {
    let mut rig = Rig::new(5.0, SheddingConfig::default());
    let mut down = Vec::new();
    while rig.windows_to_change(LATE, 10) == Some(2) {
        down.push(rig.shedder.fps());
    }
    assert_eq!(down, [2.5, 1.25, 1.0]);
    assert_eq!(rig.shedder.rate().shed_steps, 3);
    let mut up = Vec::new();
    while rig.windows_to_change(PROMPT, 10) == Some(5) {
        up.push(rig.shedder.fps());
    }
    assert_eq!(up, [1.25, 2.5, 5.0]);
    assert_eq!(rig.shedder.rate().shed_steps, 0);
}

/// One late window, or a late minority in every window, is not lag that
/// stays high.
#[test]
fn a_spike_lowers_nothing() {
    let mut rig = Rig::new(5.0, SheddingConfig::default());
    for _ in 0..20 {
        assert!(!rig.window(&[LATE; 5]));
        assert!(!rig.window(&[LATE, LATE, PROMPT, PROMPT]));
    }
    assert_eq!(rig.shedder.fps(), 5.0);
}

/// Hysteresis: lag that is under the threshold but over half of it holds
/// the rate where it is.
#[test]
fn slow_results_neither_lower_nor_raise() {
    let mut rig = Rig::new(5.0, SheddingConfig::default());
    assert_eq!(rig.windows_to_change(SLOW, 50), None);
    rig.windows_to_change(LATE, 2).unwrap();
    assert_eq!(rig.windows_to_change(SLOW, 50), None);
    assert_eq!(rig.shedder.fps(), 2.5);
}

/// A request that is not late yet says nothing: it does not outvote the
/// late result before it.
#[test]
fn a_request_not_yet_late_is_not_counted() {
    let mut rig = Rig::new(5.0, SheddingConfig::default());
    for expected in [false, true] {
        rig.shedder.observe(LATE);
        rig.now += rig.shedder.config.window;
        assert_eq!(rig.shedder.tick(rig.now, Some(SLOW)), expected);
    }
}

/// A detector too slow to answer within a window sheds on the request still
/// out, and a camera with nothing to infer is restored.
#[test]
fn silence_is_late_only_while_a_request_is_out() {
    let mut rig = Rig::new(5.0, SheddingConfig::default());
    for expected in [false, true] {
        rig.now += rig.shedder.config.window;
        assert_eq!(rig.shedder.tick(rig.now, Some(LATE)), expected);
    }
    assert_eq!(rig.shedder.fps(), 2.5);
    let restored = (0..5).filter(|_| rig.window(&[])).count();
    assert_eq!((restored, rig.shedder.fps()), (1, 5.0));
}

/// While the load that caused it stays, each failed raise waits twice as
/// long for the next, up to the cap; a raise that lasts resets the wait.
#[test]
fn a_raise_that_fails_is_retried_ever_less_often() {
    let config = SheddingConfig {
        max_restore_windows: 30,
        ..SheddingConfig::default()
    };
    let mut rig = Rig::new(5.0, config);
    rig.windows_to_change(LATE, 2).unwrap();
    for wait in [5, 10, 20, 30, 30] {
        assert_eq!(rig.windows_to_change(PROMPT, 100), Some(wait));
        rig.windows_to_change(LATE, 2).unwrap();
    }
    assert_eq!(rig.windows_to_change(PROMPT, 100), Some(30));
    // The configured rate holds for as long as the wait was.
    assert_eq!(rig.windows_to_change(PROMPT, 30), None);
    rig.windows_to_change(LATE, 2).unwrap();
    assert_eq!(rig.windows_to_change(PROMPT, 100), Some(5));
}

/// A raise lasts by the time it held, not by an unbroken run of prompt
/// windows: slow ones among them do not make the next wait longer.
#[test]
fn a_raise_that_holds_through_slow_windows_has_lasted() {
    let mut rig = Rig::new(5.0, SheddingConfig::default());
    rig.windows_to_change(LATE, 2).unwrap();
    for wait in [5, 10] {
        assert_eq!(rig.windows_to_change(PROMPT, 100), Some(wait));
        rig.windows_to_change(LATE, 2).unwrap();
    }
    assert_eq!(rig.windows_to_change(PROMPT, 100), Some(20));
    for _ in 0..10 {
        assert!(!rig.window(&[PROMPT; 5]));
        assert!(!rig.window(&[SLOW; 5]));
    }
    rig.windows_to_change(LATE, 2).unwrap();
    assert_eq!(rig.windows_to_change(PROMPT, 100), Some(5));
}

/// One window short of the wait has not lasted.
#[test]
fn a_raise_lowered_just_before_its_wait_is_over_has_failed() {
    let mut rig = Rig::new(5.0, SheddingConfig::default());
    rig.windows_to_change(LATE, 2).unwrap();
    assert_eq!(rig.windows_to_change(PROMPT, 100), Some(5));
    for lag in [PROMPT, SLOW] {
        assert!(!rig.window(&[lag; 5]));
    }
    // Lowered in the fourth window after the raise.
    rig.windows_to_change(LATE, 2).unwrap();
    assert_eq!(rig.windows_to_change(PROMPT, 100), Some(10));
}

/// Results a little over a threshold longer than the window still shed: the
/// window stretches to hold one.
#[test]
fn a_threshold_longer_than_the_window_still_sheds() {
    let config = SheddingConfig {
        lag_threshold: Duration::from_secs(10),
        ..SheddingConfig::default()
    };
    let start = Instant::now();
    let mut shedder = RateShedder::new(5.0, config);
    // One request after another, each answered 12 s after its frame.
    let changed = (0..60).find(|second| {
        if second % 12 == 0 && *second > 0 {
            shedder.observe(Duration::from_secs(12));
        }
        let waiting = Duration::from_secs(second % 12);
        shedder.tick(start + Duration::from_secs(*second), Some(waiting))
    });
    assert!(changed.is_some());
    assert_eq!(shedder.fps(), 2.5);
}

/// A camera configured at or under the floor keeps its own rate.
#[test]
fn a_floor_at_or_above_the_rate_sheds_nothing() {
    for (fps, min_fps) in [(0.5, 1.0), (5.0, 5.0), (5.0, 30.0)] {
        let config = SheddingConfig {
            min_fps,
            ..SheddingConfig::default()
        };
        let mut rig = Rig::new(fps, config);
        assert_eq!(rig.windows_to_change(LATE, 20), None);
        assert_eq!(rig.shedder.fps(), fps);
    }
}

proptest! {
    /// Whatever the lags, the rate stays between the floor and the
    /// configured rate, moves one step at a time, and a long prompt spell
    /// always brings the configured rate back.
    #[test]
    fn the_rate_is_bounded_and_always_recovers(
        fps in 0.5f32..30.0,
        min_fps in 0.5f32..30.0,
        windows in prop::collection::vec(prop::collection::vec(0u64..3_000, 0..8), 0..200),
    ) {
        let config = SheddingConfig { min_fps, ..SheddingConfig::default() };
        let mut rig = Rig::new(fps, config.clone());
        for lags in windows {
            let (before, steps) = (rig.shedder.fps(), rig.shedder.rate().shed_steps);
            let lags: Vec<_> = lags.into_iter().map(Duration::from_millis).collect();
            let changed = rig.window(&lags);
            let after = rig.shedder.fps();
            prop_assert!(after <= fps && after >= min_fps.min(fps));
            prop_assert_eq!(changed, before != after);
            prop_assert_eq!(steps.abs_diff(rig.shedder.rate().shed_steps), u32::from(changed));
        }
        for _ in 0..config.max_restore_windows * 7 {
            rig.window(&[PROMPT]);
        }
        prop_assert_eq!(rig.shedder.fps(), fps);
        prop_assert_eq!(rig.shedder.rate().shed_steps, 0);
    }
}
