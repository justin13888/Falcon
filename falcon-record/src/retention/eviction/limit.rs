//! The free space or byte quota a store is kept within.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use falcon_core::{EventBus, EvictionLimit, HealthSignal};
use falcon_storage::DiskPressure;
use metrics::gauge;

use super::EvictionConfig;
use super::rate::WriteRate;

/// Where the room left for footage is read.
pub(super) enum Space {
    Disk(Arc<dyn DiskPressure>),
    /// The most footage bytes the store may hold.
    Quota(u64),
}

/// One limit on the footage stored, and whether it is being enforced.
pub(in crate::retention) struct StoreLimit {
    pub(super) space: Space,
    pub(super) config: EvictionConfig,
    /// The limit's own component (core/event-bus.md), edge-triggered.
    pub(super) health: HealthSignal,
    pub(super) bus: Arc<dyn EventBus>,
    /// Mirrors the `falcon_storage_eviction_active` gauge.
    pub(super) active: AtomicBool,
}

impl StoreLimit {
    pub(super) fn new(space: Space, config: EvictionConfig, bus: Arc<dyn EventBus>) -> Self {
        let component = match space {
            Space::Disk(_) => "storage:disk",
            Space::Quota(_) => "storage:quota",
        };
        Self {
            space,
            config,
            health: HealthSignal::new(component, bus.clone()),
            bus,
            active: AtomicBool::new(false),
        }
    }

    pub(super) fn kind(&self) -> EvictionLimit {
        match self.space {
            Space::Disk(_) => EvictionLimit::Disk,
            Space::Quota(_) => EvictionLimit::StoreQuota,
        }
    }

    /// The free bytes below which eviction starts, and at which it stops.
    ///
    /// `room` is all the space eviction can make: what is free and what
    /// footage no hold pins takes. The horizon never claims more than half of it, or a store too
    /// small for an hour of footage would keep none.
    pub(super) fn thresholds(&self, rate: WriteRate, room: u64) -> (u64, u64) {
        let horizon = rate.bytes_over(self.config.horizon).min(room / 2);
        let (floor, margin) = match self.space {
            Space::Disk(_) => (self.config.watermark_bytes, self.config.hysteresis_bytes),
            // A full quota is over its limit even with nothing being
            // written, and a small one must not go to the margin.
            Space::Quota(quota) => (1, self.config.hysteresis_bytes.min(quota / 10)),
        };
        let start = floor.max(horizon);
        (start, start.saturating_add(margin))
    }

    pub(super) fn set_active(&self, active: bool) {
        if self.active.swap(active, Ordering::Relaxed) != active {
            gauge!("falcon_storage_eviction_active", "limit" => self.kind().as_str())
                .set(if active { 1.0 } else { 0.0 });
        }
    }

    pub(super) fn recovered(&self, detail: String) {
        self.set_active(false);
        self.health.recover(detail);
    }
}
