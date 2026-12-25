//! Component health, published on the bus when it changes.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use super::EventBus;
use super::events::{Event, EventPayload, HealthStatus, SystemHealthEvent};

/// Edge-triggered, cause-aggregating health reporter for one named
/// component.
///
/// One `HealthSignal` instance represents ONE component's aggregate state;
/// long-running tasks that can degrade and recover (camera supervisors, the
/// CV pipeline, storage eviction) call [`degrade`](Self::degrade) /
/// [`recover`](Self::recover) freely: a `SystemHealth` event is published
/// only on the aggregate state *transition*, never repeated, so a failure
/// loop firing every iteration produces exactly one `Degraded` event and
/// its eventual recovery exactly one `Up`.
///
/// Internally the signal keeps a **set of active degradation causes**.
/// [`degrade_cause`](Self::degrade_cause) adds a cause and publishes
/// `Degraded` only when the set was empty; [`recover_cause`](Self::recover_cause)
/// removes a cause and publishes `Up` only when the **last** cause clears.
/// Independent writers that genuinely overlap on one component (the CV
/// scheduler's decode-failure and codec-gate paths on `cv:camera:{id}`, the
/// two deferred-write queues on `cv:persistence`) must share one instance
/// (see [`HealthRegistry`]) **and** use distinct cause keys, so one writer's
/// recovery can never mask another's standing degradation. The plain
/// [`degrade`](Self::degrade) / [`recover`](Self::recover) pair is the
/// single-writer convenience over one default cause.
///
/// The pinned component-name convention lives in
/// [core/event-bus](../../docs/core/event-bus.md).
pub struct HealthSignal {
    component: String,
    bus: Arc<dyn EventBus>,
    causes: Mutex<BTreeSet<String>>,
}

/// The cause key behind the single-writer [`HealthSignal::degrade`] /
/// [`HealthSignal::recover`] convenience pair.
const DEFAULT_CAUSE: &str = "default";

impl std::fmt::Debug for HealthSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HealthSignal")
            .field("component", &self.component)
            .field("causes", &*self.causes())
            .finish_non_exhaustive()
    }
}

impl HealthSignal {
    #[must_use]
    pub fn new(component: impl Into<String>, bus: Arc<dyn EventBus>) -> Self {
        Self {
            component: component.into(),
            bus,
            causes: Mutex::new(BTreeSet::new()),
        }
    }

    #[must_use]
    pub fn component(&self) -> &str {
        &self.component
    }

    #[must_use]
    pub fn is_degraded(&self) -> bool {
        !self.causes().is_empty()
    }

    fn causes(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        // The signal is a plain data holder: no code path can panic while
        // holding the lock, so poisoning is unreachable; recover regardless.
        self.causes.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn publish(&self, status: HealthStatus, detail: String) {
        self.bus
            .publish(Event::new(EventPayload::SystemHealth(SystemHealthEvent {
                component: self.component.clone(),
                status,
                detail: Some(detail),
            })));
    }

    /// Mark the component degraded (single-writer convenience over the
    /// default cause). Publishes `SystemHealth { Degraded }` only on the
    /// healthy→degraded edge.
    pub fn degrade(&self, detail: impl Into<String>) {
        self.degrade_cause(DEFAULT_CAUSE, detail);
    }

    /// Mark the component healthy again (single-writer convenience over the
    /// default cause). Publishes `SystemHealth { Up }` only if the component
    /// was previously degraded and no other cause is still active.
    pub fn recover(&self, detail: impl Into<String>) {
        self.recover_cause(DEFAULT_CAUSE, detail);
    }

    /// Add `cause` to the component's active degradations. Publishes
    /// `SystemHealth { Degraded }` only on the aggregate healthy→degraded
    /// edge (the set was empty); adding a second cause to an
    /// already-degraded component publishes nothing.
    pub fn degrade_cause(&self, cause: impl Into<String>, detail: impl Into<String>) {
        let newly_degraded = {
            let mut causes = self.causes();
            let was_healthy = causes.is_empty();
            causes.insert(cause.into());
            was_healthy
        };
        if newly_degraded {
            self.publish(HealthStatus::Degraded, detail.into());
        }
    }

    /// Clear `cause` from the component's active degradations. Publishes
    /// `SystemHealth { Up }` only when the **last** cause clears; clearing a
    /// cause that was never set, or one of several active causes, publishes
    /// nothing.
    pub fn recover_cause(&self, cause: impl AsRef<str>, detail: impl Into<String>) {
        let now_healthy = {
            let mut causes = self.causes();
            causes.remove(cause.as_ref()) && causes.is_empty()
        };
        if now_healthy {
            self.publish(HealthStatus::Up, detail.into());
        }
    }
}

/// Deduplicating construction point for [`HealthSignal`]s: one shared
/// instance per component name, process-wide within the registry's scope.
///
/// A `HealthSignal` is edge-triggered per **instance**, so two instances
/// naming the same component desynchronize — one's recovery publishes `Up`
/// while the other still holds a degradation, permanently masking it. Every
/// writer of a shared component must therefore obtain the signal from one
/// registry ([`component`](Self::component) returns the existing instance
/// or creates it) and degrade under its own cause key
/// ([`HealthSignal::degrade_cause`]). Entries live until
/// [`forget`](Self::forget) — component state (the active cause set) must
/// survive between lookups, so callers need not retain the `Arc`; dynamic
/// per-entity components (a removed camera's `cv:camera:{id}`) are dropped
/// by their owner's teardown path calling `forget`.
pub struct HealthRegistry {
    bus: Arc<dyn EventBus>,
    signals: Mutex<HashMap<String, Arc<HealthSignal>>>,
}

impl std::fmt::Debug for HealthRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HealthRegistry").finish_non_exhaustive()
    }
}

impl HealthRegistry {
    #[must_use]
    pub fn new(bus: Arc<dyn EventBus>) -> Arc<Self> {
        Arc::new(Self {
            bus,
            signals: Mutex::new(HashMap::new()),
        })
    }

    /// The shared [`HealthSignal`] for `component` — the existing instance,
    /// or a fresh healthy one created on first lookup.
    #[must_use]
    pub fn component(&self, component: impl Into<String>) -> Arc<HealthSignal> {
        let component = component.into();
        let mut signals = self.signals.lock().unwrap_or_else(|e| e.into_inner());
        signals
            .entry(component)
            .or_insert_with_key(|name| Arc::new(HealthSignal::new(name.clone(), self.bus.clone())))
            .clone()
    }

    /// Drop `component`'s entry. For dynamic per-entity components whose
    /// entity was removed (a deregistered camera's `cv:camera:{id}`): the
    /// owner recovers its causes first, then forgets, so a later re-add
    /// starts from a fresh, healthy signal.
    pub fn forget(&self, component: &str) {
        self.signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(component);
    }
}
