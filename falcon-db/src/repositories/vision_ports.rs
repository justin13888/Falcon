//! The vision subsystem's ports (adr/0077): the bundle is
//! the adapter the composition root hands `falcon-vision`, so analysis never
//! depends on this crate. Each method forwards to the one repository that
//! owns the row.

use super::Repositories;

#[async_trait::async_trait]
impl falcon_core::DetectionSink for Repositories {
    async fn insert_detection(
        &self,
        row: &falcon_core::DetectionEventRow,
    ) -> Result<(), falcon_core::PortError> {
        self.detections
            .insert(row)
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn record_face_match(
        &self,
        row: &falcon_core::FaceMatchRow,
    ) -> Result<(), falcon_core::PortError> {
        self.faces
            .record_match(row)
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn record_face_sighting(
        &self,
        row: &falcon_core::FaceSightingRow,
    ) -> Result<(), falcon_core::PortError> {
        self.face_sightings
            .record(row)
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn insert_sound_event(
        &self,
        row: &falcon_core::AudioEventRow,
    ) -> Result<(), falcon_core::PortError> {
        self.audio
            .insert(row)
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn record_activity(
        &self,
        row: &falcon_core::ActivityBucketRow,
    ) -> Result<(), falcon_core::PortError> {
        self.activity
            .upsert(row)
            .await
            .map_err(falcon_core::PortError::new)
    }
}

#[async_trait::async_trait]
impl falcon_core::ReviewSink for Repositories {
    async fn upsert_review_item(
        &self,
        row: &falcon_core::ReviewItemRow,
    ) -> Result<(), falcon_core::PortError> {
        self.reviews
            .upsert(row)
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn close_open_review_items(
        &self,
        camera_id: Option<falcon_core::CameraId>,
        keep: Option<falcon_core::ReviewItemId>,
    ) -> Result<u64, falcon_core::PortError> {
        self.reviews
            .close_open(camera_id, keep)
            .await
            .map_err(falcon_core::PortError::new)
    }
}

#[async_trait::async_trait]
impl falcon_core::FaceGallery for Repositories {
    async fn list_enrollments(
        &self,
    ) -> Result<Vec<falcon_core::FaceEnrollment>, falcon_core::PortError> {
        self.faces
            .list_enrollments()
            .await
            .map_err(falcon_core::PortError::new)
    }

    async fn get_identity(
        &self,
        id: falcon_core::FaceIdentityId,
    ) -> Result<Option<falcon_core::FaceIdentity>, falcon_core::PortError> {
        self.faces
            .get_identity(id)
            .await
            .map_err(falcon_core::PortError::new)
    }
}
