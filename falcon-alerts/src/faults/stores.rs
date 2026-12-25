//! Faults of the stores and their replicas.

use std::collections::HashMap;

use falcon_core::{
    AlertNotification, AlertTrigger, EvictionLimit, HealthStatus, ReplicaBacklog, SystemHealthEvent,
};
use jiff::Timestamp;

use super::fault::{Fault, FaultKind};
use super::{FaultMonitor, LAG_AFTER, Open, between, failed};

impl FaultMonitor {
    pub(super) async fn check_replicas(
        &self,
        lags: &mut HashMap<String, Open>,
        now: Timestamp,
    ) -> Vec<AlertNotification> {
        let backlogs = match self.engine.replica_backlogs().await {
            Ok(backlogs) => backlogs,
            Err(e) => {
                failed(&e, AlertTrigger::ReplicationLag);
                return Vec::new();
            }
        };
        let behind: Vec<ReplicaBacklog> = backlogs
            .into_iter()
            .filter(|b| between(b.oldest_queued_at, now) >= LAG_AFTER)
            .collect();
        lags.retain(|target, _| behind.iter().any(|b| &b.target == target));
        let mut raised = Vec::new();
        for ReplicaBacklog {
            target,
            oldest_queued_at,
        } in behind
        {
            let open = lags
                .entry(target.clone())
                .or_insert_with(|| Open::since(oldest_queued_at));
            let fault = Fault {
                // How far behind it is, not for how long it has been.
                lasted: between(oldest_queued_at, now),
                ..open.fault(FaultKind::ReplicationLag { target }, None, now)
            };
            raised.extend(self.put(&fault, &mut open.heard).await.unwrap_or_default());
        }
        raised
    }

    pub(super) async fn store_health(
        &self,
        health: SystemHealthEvent,
        at: Timestamp,
    ) -> Vec<AlertNotification> {
        let SystemHealthEvent {
            component,
            status,
            detail,
        } = health;
        let mut state = self.state.lock().await;
        // Eviction is told of by what it deletes; its health says when an
        // occurrence of it is over.
        let limit = match component.as_str() {
            "storage:disk" => Some(EvictionLimit::Disk),
            "storage:quota" => Some(EvictionLimit::StoreQuota),
            other if other.starts_with("storage:") => None,
            _ => return Vec::new(),
        };
        if let Some(limit) = limit {
            // Its health also degrades anew: a settings change replaces the
            // sweeper, and one replaced mid-spell never reports recovery.
            state.evictions.remove(&limit);
            return Vec::new();
        }
        if status == HealthStatus::Up {
            state.stores.remove(&component);
            return Vec::new();
        }
        let detail = detail.unwrap_or_else(|| format!("{component} is failing"));
        let (open, detail) = state
            .stores
            .entry(component.clone())
            .or_insert_with(|| (Open::since(at), detail));
        self.store_failure(&component, open, detail, at).await
    }

    pub(super) async fn store_failure(
        &self,
        component: &str,
        open: &mut Open,
        detail: &str,
        now: Timestamp,
    ) -> Vec<AlertNotification> {
        let kind = FaultKind::StorageFailure {
            component: component.to_owned(),
            detail: detail.to_owned(),
        };
        let fault = open.fault(kind, None, now);
        self.put(&fault, &mut open.heard).await.unwrap_or_default()
    }
}
