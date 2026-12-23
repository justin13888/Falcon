//! Lowering one camera's analysis rate while the machine cannot keep up
//! (adr/0062).
//!
//! Lag cannot grow without bound, since a camera has one request out at a
//! time, but a saturated pool still answers late and spends its time on
//! frames from every camera. [`RateShedder`] watches how far behind the
//! camera's results come, halves its analysis rate while they stay late, down
//! to a floor, and doubles it back once they are prompt again.

use std::time::{Duration, Instant};

use falcon_core::AnalysisRate;

/// The least a rate is ever lowered to, whatever the configured floor.
const LEAST_FPS: f32 = 0.1;

/// When an analyzer lowers and restores its analysis rate.
#[derive(Debug, Clone)]
pub struct SheddingConfig {
    /// The rate is never lowered below this. At or above the camera's
    /// analysis rate, it is never lowered at all.
    pub min_fps: f32,
    /// Analysis lag, from a frame's arrival to its detections, above which
    /// a result is late. Lag must fall to half of it for the rate to rise.
    pub lag_threshold: Duration,
    /// How long results are gathered before they are judged, `lag_threshold`
    /// at least.
    pub window: Duration,
    /// Windows in a row with most results late that lower the rate a step.
    pub shed_windows: u32,
    /// Windows in a row with prompt results that raise it a step.
    pub restore_windows: u32,
    /// `restore_windows` doubles, up to this, each time a raised rate has
    /// to be lowered again.
    pub max_restore_windows: u32,
}

impl Default for SheddingConfig {
    fn default() -> Self {
        Self {
            min_fps: 1.0,
            lag_threshold: Duration::from_secs(1),
            window: Duration::from_secs(3),
            shed_windows: 2,
            restore_windows: 5,
            max_restore_windows: 100,
        }
    }
}

/// The results of one window.
#[derive(Debug, Default)]
struct Window {
    ends: Option<Instant>,
    results: u32,
    /// Results past the threshold.
    late: u32,
    /// Results past half of it, the late ones included.
    slow: u32,
}

/// One camera's analysis rate, as its lag allows.
#[derive(Debug)]
pub(crate) struct RateShedder {
    config: SheddingConfig,
    configured_fps: f32,
    floor: f32,
    /// How many times the rate is halved.
    steps: u32,
    window: Window,
    late_windows: u32,
    prompt_windows: u32,
    /// Prompt windows the next raise takes.
    restore_after: u32,
    /// Windows judged since the last raise, until it has lasted as long as
    /// it waited or is lowered again.
    trying: Option<u32>,
}

impl RateShedder {
    pub(crate) fn new(configured_fps: f32, mut config: SheddingConfig) -> Self {
        // In a shorter window, a request out all through it is not yet late
        // when it ends, and reads as an idle camera.
        config.window = config.window.max(config.lag_threshold);
        Self {
            configured_fps,
            floor: config.min_fps.max(LEAST_FPS),
            steps: 0,
            window: Window::default(),
            late_windows: 0,
            prompt_windows: 0,
            restore_after: config.restore_windows,
            trying: None,
            config,
        }
    }

    /// The rate to analyse at.
    fn fps(&self) -> f32 {
        self.fps_at(self.steps)
    }

    /// The same, with how many steps below the configured rate it is.
    pub(crate) fn rate(&self) -> AnalysisRate {
        AnalysisRate {
            fps: self.fps(),
            shed_steps: self.steps,
        }
    }

    /// Never above the configured rate, nor below the lower of that and the
    /// floor.
    fn fps_at(&self, steps: u32) -> f32 {
        let halved = (0..steps).fold(self.configured_fps, |fps, _| fps / 2.0);
        halved.max(self.floor.min(self.configured_fps))
    }

    /// A result came back `lag` after its frame arrived.
    pub(crate) fn observe(&mut self, lag: Duration) {
        self.window.results += 1;
        self.window.late += u32::from(lag > self.config.lag_threshold);
        self.window.slow += u32::from(lag > self.config.lag_threshold / 2);
    }

    /// Judge the window if it is over by `now`. `waiting` is how far behind
    /// the request still out already is: once late it counts, so a detector
    /// too slow to answer within a window is not taken for an idle camera.
    /// Returns whether the rate changed.
    pub(crate) fn tick(&mut self, now: Instant, waiting: Option<Duration>) -> bool {
        let ends = *self
            .window
            .ends
            .get_or_insert_with(|| now + self.config.window);
        if now < ends {
            return false;
        }
        if let Some(lag) = waiting.filter(|lag| *lag > self.config.lag_threshold) {
            self.observe(lag);
        }
        let window = std::mem::replace(
            &mut self.window,
            Window {
                ends: Some(now + self.config.window),
                ..Window::default()
            },
        );
        self.trying = self.trying.map(|windows| windows + 1);
        if self.trying.is_some_and(|held| held >= self.restore_after) {
            // The last raise lasted.
            self.trying = None;
            self.restore_after = self.config.restore_windows;
        }
        // No results at all is prompt: the camera asked for nothing.
        if window.late * 2 > window.results {
            self.prompt_windows = 0;
            self.late_windows += 1;
            self.late_windows >= self.config.shed_windows && self.lower()
        } else if window.slow * 10 <= window.results {
            self.late_windows = 0;
            self.prompt_windows += 1;
            self.prompt_windows >= self.restore_after && self.raise()
        } else {
            self.late_windows = 0;
            self.prompt_windows = 0;
            false
        }
    }

    fn lower(&mut self) -> bool {
        self.late_windows = 0;
        if self.fps_at(self.steps + 1) >= self.fps() {
            return false;
        }
        if self.trying.take().is_some() {
            self.restore_after = self
                .restore_after
                .saturating_mul(2)
                .min(self.config.max_restore_windows);
        }
        self.steps += 1;
        true
    }

    fn raise(&mut self) -> bool {
        self.prompt_windows = 0;
        if self.steps == 0 {
            return false;
        }
        self.steps -= 1;
        self.trying = Some(0);
        true
    }
}

#[cfg(test)]
mod tests;
