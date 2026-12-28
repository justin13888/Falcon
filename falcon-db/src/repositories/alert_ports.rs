//! The alerting ports (adr/0077, adr/0072) over the repository bundle: the
//! adapter the composition root hands `falcon-alerts`, so the rule engine
//! and the outbox worker never depend on this crate.

use crate::DbError;
use async_trait::async_trait;
use falcon_core::{
    AlertAudience, AlertChannel, AlertChannelId, AlertDelivery, AlertDeliveryId, AlertNotification,
    AlertOutbox, AlertRule, AlertRuleId, AlertStore, AlertTrigger, ArmingState, CameraGroupId,
    CameraId, DueDelivery, PortError, ReplicaBacklog, UserId,
};
use jiff::Timestamp;

use super::Repositories;
use crate::types::Role;

#[async_trait]
impl AlertStore for Repositories {
    async fn enabled_rules(&self) -> Result<Vec<AlertRule>, PortError> {
        self.alert_rules
            .list_enabled()
            .await
            .map_err(PortError::new)
    }

    /// An admin, or an account with `all_cameras`, sees every camera; any
    /// other its camera grants and its granted groups' current members,
    /// read now (adr/0039, adr/0049).
    async fn audience(&self, user: UserId) -> Result<Option<AlertAudience>, PortError> {
        let Some(account) = self.users.get(user).await.map_err(PortError::new)? else {
            return Ok(None);
        };
        if account.disabled {
            return Ok(None);
        }
        if account.role == Role::Admin || account.all_cameras {
            return Ok(Some(AlertAudience::All));
        }
        let grants = self
            .grants
            .cameras_for_user(user)
            .await
            .map_err(PortError::new)?;
        Ok(Some(AlertAudience::Only(grants.into_iter().collect())))
    }

    async fn arming(&self) -> Result<ArmingState, PortError> {
        self.arming.get().await.map_err(PortError::new)
    }

    async fn camera_name(&self, camera: CameraId) -> Result<Option<String>, PortError> {
        Ok(self
            .cameras
            .get(camera)
            .await
            .map_err(PortError::new)?
            .map(|c| c.name))
    }

    async fn camera_groups_of(&self, camera: CameraId) -> Result<Vec<CameraGroupId>, PortError> {
        self.camera_groups
            .groups_of_camera(camera)
            .await
            .map_err(PortError::new)
    }

    async fn last_notified(
        &self,
        rule: AlertRuleId,
        trigger: AlertTrigger,
        camera: Option<CameraId>,
    ) -> Result<Option<Timestamp>, PortError> {
        self.alert_notifications
            .last_notified(rule, trigger, camera)
            .await
            .map_err(PortError::new)
    }

    async fn channels(&self, user: UserId) -> Result<Vec<AlertChannel>, PortError> {
        self.alert_channels
            .list_for_user(user)
            .await
            .map_err(PortError::new)
    }

    async fn record_notification(
        &self,
        notification: &AlertNotification,
        deliveries: &[AlertDelivery],
    ) -> Result<bool, PortError> {
        self.alert_notifications
            .record(notification, deliveries)
            .await
            .map_err(PortError::new)
    }

    async fn replica_backlogs(&self) -> Result<Vec<ReplicaBacklog>, PortError> {
        self.replication.backlogs().await.map_err(PortError::new)
    }
}

#[async_trait]
impl AlertOutbox for Repositories {
    async fn due(&self, now: Timestamp, limit: u32) -> Result<Vec<DueDelivery>, PortError> {
        self.alert_outbox
            .due(now, limit)
            .await
            .map_err(PortError::new)
    }

    async fn claim(
        &self,
        id: AlertDeliveryId,
        seen: Timestamp,
        lease_until: Timestamp,
    ) -> Result<bool, PortError> {
        self.alert_outbox
            .claim(id, seen, lease_until)
            .await
            .map_err(PortError::new)
    }

    async fn delivered(
        &self,
        id: AlertDeliveryId,
        attempts: u32,
        at: Timestamp,
    ) -> Result<(), PortError> {
        self.alert_outbox
            .delivered(id, attempts, at)
            .await
            .map_err(PortError::new)
    }

    async fn failed(
        &self,
        id: AlertDeliveryId,
        attempts: u32,
        retry_at: Option<Timestamp>,
        error: &str,
    ) -> Result<(), PortError> {
        self.alert_outbox
            .failed(id, attempts, retry_at, error)
            .await
            .map_err(PortError::new)
    }

    async fn drop_channel(&self, id: AlertChannelId) -> Result<(), PortError> {
        match self.alert_channels.delete(id).await {
            Ok(()) | Err(DbError::NotFound { .. }) => Ok(()),
            Err(e) => Err(PortError::new(e)),
        }
    }

    async fn prune_before(&self, cutoff: Timestamp) -> Result<u64, PortError> {
        self.alert_notifications
            .prune_before(cutoff)
            .await
            .map_err(PortError::new)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::CameraId;

    use super::*;
    use crate::Pool;
    use crate::repositories::user::tests::user;

    /// A disabled or missing account hears nothing; an admin or an
    /// all-cameras account hears every camera; anyone else only its grants.
    #[tokio::test]
    async fn audience_follows_role_grants_and_disabled() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repos = Repositories::from_pool(pool);
        assert_eq!(repos.audience(UserId::new()).await.unwrap(), None);

        let mut admin = user("alice");
        admin.role = Role::Admin;
        let mut all = user("bob");
        all.all_cameras = true;
        let granted = user("carol");
        let mut disabled = user("dave");
        disabled.role = Role::Admin;
        disabled.disabled = true;
        for u in [&admin, &all, &granted, &disabled] {
            repos.users.create(u).await.unwrap();
        }
        let now = Timestamp::now();
        let camera = crate::types::Camera {
            id: CameraId::new(),
            name: "porch".into(),
            url: "synthetic://x".into(),
            transport: "tcp".into(),
            state: falcon_core::CameraState::Disabled,
            state_detail: None,
            created_at: now,
            updated_at: now,
        };
        repos.cameras.create(&camera).await.unwrap();
        repos
            .grants
            .replace(granted.id, &[camera.id])
            .await
            .unwrap();

        assert_eq!(
            repos.audience(admin.id).await.unwrap(),
            Some(AlertAudience::All)
        );
        assert_eq!(
            repos.audience(all.id).await.unwrap(),
            Some(AlertAudience::All)
        );
        assert_eq!(
            repos.audience(granted.id).await.unwrap(),
            Some(AlertAudience::Only([camera.id].into_iter().collect()))
        );
        assert_eq!(repos.audience(disabled.id).await.unwrap(), None);
        assert_eq!(
            repos.camera_name(camera.id).await.unwrap().as_deref(),
            Some("porch")
        );
        assert_eq!(repos.camera_name(CameraId::new()).await.unwrap(), None);

        // A group grant adds the group's current members to the audience,
        // and the camera's groups are read as they are now (adr/0049).
        let other = crate::types::Camera {
            id: CameraId::new(),
            name: "yard".into(),
            ..camera.clone()
        };
        repos.cameras.create(&other).await.unwrap();
        let group = crate::CameraGroup {
            id: CameraGroupId::new(),
            name: "Outside".into(),
            position: 0,
            cameras: vec![other.id],
            created_at: now,
            updated_at: now,
        };
        repos.camera_groups.create(&group).await.unwrap();
        repos
            .grants
            .replace_groups(granted.id, &[group.id])
            .await
            .unwrap();
        assert_eq!(
            repos.audience(granted.id).await.unwrap(),
            Some(AlertAudience::Only(
                [camera.id, other.id].into_iter().collect()
            ))
        );
        assert_eq!(
            repos.camera_groups_of(other.id).await.unwrap(),
            vec![group.id]
        );
        assert!(repos.camera_groups_of(camera.id).await.unwrap().is_empty());
    }
}
