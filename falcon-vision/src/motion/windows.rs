//! Recording windows keyed on when a frame reached ingest (#110).
//!
//! A gate's force-open and cooldown windows are opened by events — an ONVIF
//! edge, a qualifying sound — that arrive while the recorder may still be
//! deciding frames from seconds ago. Comparing each frame against the
//! window in force when it is *decided* shifts the recorded span by the
//! recorder's lag: the tail of real motion goes unmarked once the lag
//! exceeds the cooldown, and frames from before the motion are marked while
//! it is live. [`ArrivalWindows`] instead keeps each window as an interval
//! of arrival instants, stamped on the clock that stamps
//! `MediaFrame::received_at`, and answers for the frame's own arrival.

use std::collections::VecDeque;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};

/// Most windows a gate keeps for a recorder that has not reached them yet.
/// Past it the two oldest coalesce into the span covering both, so an
/// overflow records more than it should, never less.
pub(super) const MAX_WINDOWS: usize = 64;

/// How far behind the newest frame decided a closed window must end before
/// it is dropped. Frames are decided in roughly arrival order, but not
/// exactly: a camera's audio and video interleave. The slack keeps a window
/// for those stragglers; the cap bounds memory regardless. A frame further
/// behind than the slack is the wall clock stepping back, and restarts the
/// horizon from it. A window is dropped only once the recorder has decided
/// a frame within the slack of it, so one opened on a clock that stepped
/// back survives the frames from before the step still queued ahead of it.
pub(super) const PRUNE_SLACK: SignedDuration = SignedDuration::from_secs(60);

/// How far the wall clock must read behind an open motion's start, net of
/// the motion's monotonic age, to be a backward step rather than the
/// drift of a slewing clock against the monotonic one.
pub(super) const STEP_TOLERANCE: SignedDuration = SignedDuration::from_millis(100);

/// `at + span`, saturating at the end of time rather than failing: a window
/// too long to represent is one that never closes.
pub(super) fn after(at: Timestamp, span: Duration) -> Timestamp {
    SignedDuration::try_from(span)
        .ok()
        .and_then(|span| at.checked_add(span).ok())
        .unwrap_or(Timestamp::MAX)
}

/// `at - span`, saturating at the start of time.
fn since(at: Timestamp, span: Duration) -> Timestamp {
    SignedDuration::try_from(span)
        .ok()
        .and_then(|span| at.checked_sub(span).ok())
        .unwrap_or(Timestamp::MIN)
}

/// The arrival instant before which a closed window can match no frame,
/// given the newest frame decided.
fn horizon(newest: Timestamp) -> Timestamp {
    newest.checked_sub(PRUNE_SLACK).unwrap_or(Timestamp::MIN)
}

/// One window of arrival instants: `[start, end)`, or open-ended from
/// `start` while `end` is `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Window {
    start: Timestamp,
    end: Option<Timestamp>,
    /// Since the window closed, the recorder has decided a frame inside it
    /// or within the slack before it, so it is deciding frames on the clock
    /// the window was opened on; only then can it be past the window.
    reached: bool,
}

impl Window {
    fn new(start: Timestamp, end: Option<Timestamp>) -> Self {
        Self {
            start,
            end,
            reached: false,
        }
    }

    fn contains(&self, at: Timestamp) -> bool {
        self.start <= at && self.end.is_none_or(|end| at < end)
    }

    /// Whether the closed window has `at` inside it or within the slack
    /// before it: a frame the recorder decides on the window's own clock on
    /// its way through it. One past its end may be the far side of a clock
    /// step, and an open window has no end to be past.
    fn near(&self, at: Timestamp) -> bool {
        let from = self
            .start
            .checked_sub(PRUNE_SLACK)
            .unwrap_or(Timestamp::MIN);
        self.end.is_some_and(|end| from <= at && at < end)
    }

    /// The span covering both `self` and `other`.
    fn hull(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.zip(other.end).map(|(a, b)| a.max(b)),
            reached: self.reached && other.reached,
        }
    }
}

/// A bounded set of recording windows over frame arrival instants.
#[derive(Debug, Default)]
pub(super) struct ArrivalWindows {
    /// In the order they were opened.
    windows: VecDeque<Window>,
    /// The latest arrival instant asked about since the wall clock last
    /// stepped back; windows ending well before it can no longer match a
    /// frame.
    newest_decided: Option<Timestamp>,
    /// The newest arrival decided before the clock last stepped back, until
    /// a frame arrives past it: frames within the slack of it are stragglers
    /// from before the step.
    before_step: Option<Timestamp>,
    /// The latest the wall clock has read while the open motion was live,
    /// which bounds what arrived during it before a later backward step.
    open_reach: Option<Timestamp>,
}

impl ArrivalWindows {
    /// Open a window from `start` that stays open until [`Self::close`]. A
    /// window already open is left as it is: a repeated start edge does not
    /// move the start of the motion it repeats.
    pub(super) fn open(&mut self, start: Timestamp) {
        if self.open_window().is_some() {
            return;
        }
        // Never merged into the window before it: the close places this
        // one, and must not move an end that window already has.
        self.windows.push_back(Window::new(start, None));
        self.enforce_cap();
    }

    /// Close the open motion at `stop`, recording until `end`. With none
    /// open, `[stop, end)` is added instead, so a lone stop edge still
    /// yields its cooldown.
    ///
    /// `lasted` is how long the motion was open on a monotonic clock. The
    /// stop edge is a reading of the wall clock `lasted` into the motion, so
    /// it is first [observed](Self::observe): a backward step no decided
    /// frame has shown yet splits the motion here. The open window then
    /// runs through the cooldown, and at least `lasted` from its start,
    /// which is where the motion opened on the clock it is stamped on.
    /// Without a step this is exactly `[start, end)`.
    pub(super) fn close(&mut self, stop: Timestamp, end: Timestamp, lasted: Duration) {
        self.observe(stop, lasted);
        self.open_reach = None;
        let opened_at = since(stop, lasted);
        match self.open_window() {
            Some(open) => {
                // A step back within the tolerance moves the start only
                // that little, and the window still covers it.
                open.start = open.start.min(opened_at);
                open.end = Some(end.max(after(open.start, lasted)));
            }
            None => self.add(stop, end),
        }
    }

    /// Place the open motion on the wall clock as it reads `now`, `age`
    /// after the motion opened on a monotonic clock; call it whenever a
    /// frame is decided while motion may be open. When `now - age` is
    /// further than [`STEP_TOLERANCE`] before the open window's start, the
    /// clock stepped back while the motion was live. The window is split:
    /// the part before the step closes `age` after its start, or just past
    /// the latest the clock was seen to read before the step if that is
    /// later (a forward step earlier in the motion), which covers what
    /// arrived before the step; the motion goes on open from `now - age`,
    /// where it opened on the stepped clock.
    pub(super) fn observe(&mut self, now: Timestamp, age: Duration) {
        let opened_at = since(now, age);
        let reach = self
            .open_reach
            .and_then(|reach| reach.checked_add(STEP_TOLERANCE).ok());
        let Some(open) = self.open_window() else {
            return;
        };
        if opened_at
            < open
                .start
                .checked_sub(STEP_TOLERANCE)
                .unwrap_or(Timestamp::MIN)
        {
            let until = after(open.start, age).max(reach.unwrap_or(Timestamp::MIN));
            open.end = Some(until);
            self.windows.push_back(Window::new(opened_at, None));
            self.enforce_cap();
            self.open_reach = Some(now);
        } else {
            self.open_reach = self.open_reach.max(Some(now));
        }
    }

    /// Add the closed window `[start, end)`; an empty one adds nothing.
    pub(super) fn add(&mut self, start: Timestamp, end: Timestamp) {
        if end > start {
            self.push(Window::new(start, Some(end)));
        }
    }

    /// Whether a frame that arrived at `at` falls inside any window. Also
    /// advances the pruning horizon, so call it once per decided frame.
    pub(super) fn contains(&mut self, at: Timestamp) -> bool {
        let previous = self.newest_decided;
        // The clock stepped back past the slack: every window opened since
        // ends behind the old horizon, so start it again here.
        let stepped = previous.is_some_and(|newest| at < horizon(newest));
        // A frame from just before that step, decided after the first frame
        // from after it (a camera's interleaved audio), is answered but does
        // not raise the horizon back over the windows opened since.
        let straggler = !stepped
            && self
                .before_step
                .is_some_and(|before| horizon(before) <= at && at <= before);
        if self.before_step.is_some_and(|before| at > before) {
            self.before_step = None;
        }
        let newest = match previous {
            Some(newest) if stepped => {
                self.before_step = Some(newest);
                at
            }
            Some(newest) if straggler => newest,
            Some(newest) => newest.max(at),
            None => at,
        };
        self.newest_decided = Some(newest);
        let horizon = horizon(newest);
        self.windows.retain_mut(|w| {
            w.reached |= w.near(at);
            !w.reached || w.end.is_none_or(|end| end > horizon)
        });
        self.windows.iter().any(|w| w.contains(at))
    }

    /// How many windows are held, for the bound's tests.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.windows.len()
    }

    fn open_window(&mut self) -> Option<&mut Window> {
        self.windows.iter_mut().rev().find(|w| w.end.is_none())
    }

    fn push(&mut self, window: Window) {
        // A window that starts inside the latest one extends it: re-arming
        // before a window ends lengthens it instead of adding a second.
        if let Some(last) = self.windows.back_mut()
            && window.start >= last.start
            && last.end.is_none_or(|end| window.start <= end)
        {
            *last = last.hull(window);
            return;
        }
        self.windows.push_back(window);
        self.enforce_cap();
    }

    /// Coalesce the two oldest windows until the cap holds.
    fn enforce_cap(&mut self) {
        while self.windows.len() > MAX_WINDOWS {
            if let (Some(oldest), Some(next)) = (self.windows.pop_front(), self.windows.pop_front())
            {
                self.windows.push_front(oldest.hull(next));
            }
        }
    }
}

#[cfg(test)]
mod tests;
