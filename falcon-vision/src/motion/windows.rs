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
/// horizon from it.
pub(super) const PRUNE_SLACK: SignedDuration = SignedDuration::from_secs(60);

/// `at + span`, saturating at the end of time rather than failing: a window
/// too long to represent is one that never closes.
pub(super) fn after(at: Timestamp, span: Duration) -> Timestamp {
    SignedDuration::try_from(span)
        .ok()
        .and_then(|span| at.checked_add(span).ok())
        .unwrap_or(Timestamp::MAX)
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
}

impl Window {
    fn contains(&self, at: Timestamp) -> bool {
        self.start <= at && self.end.is_none_or(|end| at < end)
    }

    /// The span covering both `self` and `other`.
    fn hull(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.zip(other.end).map(|(a, b)| a.max(b)),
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
    /// A window was added already behind the horizon: the clock stepped
    /// back while the recorder still decides frames from before the step.
    /// Pruning waits until those frames are decided and the step is seen.
    stepped_back: bool,
}

impl ArrivalWindows {
    /// Open a window from `start` that stays open until [`Self::close`]. A
    /// window already open is left as it is: a repeated start edge does not
    /// move the start of the motion it repeats.
    pub(super) fn open(&mut self, start: Timestamp) {
        if self.open_window().is_some() {
            return;
        }
        self.push(Window { start, end: None });
    }

    /// Close the open window at `end`. With none open, `[start, end)` is
    /// added instead, so a lone stop edge still yields its cooldown.
    pub(super) fn close(&mut self, start: Timestamp, end: Timestamp) {
        if let Some(open) = self.open_window() {
            open.end = Some(end.max(open.start));
            return;
        }
        self.add(start, end);
    }

    /// Add the closed window `[start, end)`; an empty one adds nothing.
    pub(super) fn add(&mut self, start: Timestamp, end: Timestamp) {
        if end > start {
            self.push(Window {
                start,
                end: Some(end),
            });
        }
    }

    /// Whether a frame that arrived at `at` falls inside any window. Also
    /// advances the pruning horizon, so call it once per decided frame.
    pub(super) fn contains(&mut self, at: Timestamp) -> bool {
        let newest = match self.newest_decided {
            // The clock stepped back past the slack: every window opened
            // since ends behind the old horizon, so start it again here.
            Some(newest) if at < horizon(newest) => {
                self.stepped_back = false;
                at
            }
            Some(newest) => newest.max(at),
            None => at,
        };
        self.newest_decided = Some(newest);
        if !self.stepped_back {
            let horizon = horizon(newest);
            self.windows
                .retain(|w| w.end.is_none_or(|end| end > horizon));
        }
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
        if let (Some(newest), Some(end)) = (self.newest_decided, window.end)
            && end <= horizon(newest)
        {
            self.stepped_back = true;
        }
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
