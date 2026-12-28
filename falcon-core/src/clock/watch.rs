//! Notices when the wall clock steps.
//!
//! Footage is stamped with the wall clock, so a step puts a false time on
//! what follows, or makes a gap or an overlap where there was none. The
//! monotonic clock does not step: whatever more or less than its time the
//! wall clock moved by is one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use jiff::{SignedDuration, Timestamp};
use metrics::counter;
use tokio_util::sync::CancellationToken;

use crate::event_bus::{Event, EventBus, EventPayload, HealthStatus, SystemHealthEvent};

const INTERVAL: Duration = Duration::from_secs(1);
/// The smallest step told of. A time service that corrects a clock by
/// slewing it moves it by at most a sixth of this in an interval.
const STEP: SignedDuration = SignedDuration::from_millis(500);
/// How long after a step the clock counts as steady again.
const STEADY_AFTER: Duration = Duration::from_secs(600);
/// The furthest apart two readings may be to count as one.
const ONE_READING: Duration = Duration::from_millis(50);

/// Watches the server's clock, as the component `clock`: degraded by each
/// step, which its detail describes, until ten minutes without another.
#[allow(missing_debug_implementations)]
pub struct ClockWatch {
    bus: Arc<dyn EventBus>,
    last: (Instant, Timestamp),
    stepped: Option<Instant>,
}

impl ClockWatch {
    #[must_use]
    pub fn new(bus: Arc<dyn EventBus>) -> Self {
        Self {
            bus,
            last: (Instant::now(), Timestamp::now()),
            stepped: None,
        }
    }

    /// Watch until `cancel` fires.
    pub async fn run(mut self, cancel: CancellationToken) {
        let mut interval = tokio::time::interval(INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                _ = interval.tick() => {}
            }
            let (before, wall) = (Instant::now(), Timestamp::now());
            // A thread that was held up between the two did not see a step.
            if before.elapsed() < ONE_READING {
                self.observe(before, wall);
            }
        }
    }

    fn observe(&mut self, now: Instant, wall: Timestamp) {
        let (then, wall_then) = std::mem::replace(&mut self.last, (now, wall));
        let passed = SignedDuration::try_from(now.saturating_duration_since(then))
            .unwrap_or(SignedDuration::MAX);
        let step = wall.duration_since(wall_then).saturating_sub(passed);
        if step.abs() >= STEP {
            self.stepped = Some(now);
            let direction = if step.is_negative() {
                "back"
            } else {
                "forward"
            };
            counter!("falcon_clock_steps_total", "direction" => direction).increment(1);
            let detail = format!(
                "the server's clock stepped {direction} {:.1} s, to {wall:.0}",
                step.abs().as_secs_f64()
            );
            tracing::warn!("{detail}");
            self.publish(HealthStatus::Degraded, detail);
        } else if self
            .stepped
            .is_some_and(|at| now.saturating_duration_since(at) >= STEADY_AFTER)
        {
            self.stepped = None;
            self.publish(HealthStatus::Up, "the server's clock is steady".into());
        }
    }

    fn publish(&self, status: HealthStatus, detail: String) {
        self.bus
            .publish(Event::new(EventPayload::SystemHealth(SystemHealthEvent {
                component: "clock".into(),
                status,
                detail: Some(detail),
            })));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use futures::{FutureExt as _, StreamExt as _};

    use super::*;
    use crate::event_bus::{BroadcastEventBus, EventStream};

    struct Watched {
        watch: ClockWatch,
        events: EventStream,
    }

    impl Watched {
        fn new() -> Self {
            let bus = Arc::new(BroadcastEventBus::new(64));
            let events = bus.subscribe();
            let mut watch = ClockWatch::new(bus);
            watch.last.1 = "2026-12-27T12:00:00Z".parse().unwrap();
            Self { watch, events }
        }

        /// `real` passes while the clock moves by `shown`: what is told.
        fn pass(&mut self, real: Duration, shown: SignedDuration) -> Vec<(HealthStatus, String)> {
            let (now, wall) = self.watch.last;
            self.watch.observe(now + real, wall + shown);
            std::iter::from_fn(|| self.events.next().now_or_never().flatten())
                .map(|event| match event.payload {
                    EventPayload::SystemHealth(health) => {
                        assert_eq!(health.component, "clock");
                        (health.status, health.detail.unwrap())
                    }
                    other => unreachable!("{other:?}"),
                })
                .collect()
        }
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_step_either_way_is_told_each_time_and_ends_once_steady() {
        use HealthStatus::{Degraded, Up};
        let mut clock = Watched::new();
        let millis = SignedDuration::from_millis;
        assert_eq!(clock.pass(SECOND, millis(1_000)), []);
        let back = clock.pass(SECOND, millis(1_000 - 3_600_000));
        let detail = "the server's clock stepped back 3600.0 s, to 2026-12-27T11:00:02Z";
        assert_eq!(back, [(Degraded, detail.to_owned())]);
        let forward = clock.pass(SECOND, millis(1_000 + 3_600_000));
        let detail = "the server's clock stepped forward 3600.0 s, to 2026-12-27T12:00:03Z";
        assert_eq!(forward, [(Degraded, detail.to_owned())]);

        // Ten minutes from the last of them.
        assert_eq!(clock.pass(599 * SECOND, millis(599_000)), []);
        let steady = clock.pass(SECOND, millis(1_000));
        assert_eq!(steady, [(Up, "the server's clock is steady".to_owned())]);
        assert_eq!(clock.pass(700 * SECOND, millis(700_000)), []);
    }

    /// Neither a clock being slewed, at the most chrony does, nor a server
    /// too busy to look is a step.
    #[test]
    fn a_slewed_clock_and_a_late_look_are_no_step() {
        let mut clock = Watched::new();
        for _ in 0..1_000 {
            assert_eq!(clock.pass(SECOND, SignedDuration::from_millis(1_083)), []);
        }
        let late = 120 * SECOND;
        assert_eq!(clock.pass(late, SignedDuration::from_secs(120)), []);
    }
}
