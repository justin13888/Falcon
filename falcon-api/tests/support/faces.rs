//! Kept faces, stored as they are: sealing them is the server's.

use std::sync::Arc;

use bytes::Bytes;
use falcon_core::{FaceMemory, PortError, UnassignedFace, UnassignedFaceId};
use falcon_db::{UnassignedFaceRepo, UnassignedFaceRow, decode_embedding, encode_embedding};
use jiff::Timestamp;

pub struct PlainFaces(pub Arc<dyn UnassignedFaceRepo>);

#[async_trait::async_trait]
impl FaceMemory for PlainFaces {
    async fn remember(&self, face: &UnassignedFace, jpeg: Bytes) -> Result<(), PortError> {
        let row = UnassignedFaceRow {
            id: face.id,
            sighting_id: face.sighting_id,
            camera_id: face.camera_id,
            seen_at: face.seen_at,
            embedding: encode_embedding(&face.embedding),
        };
        self.0.insert(&row, &jpeg).await.map_err(PortError::new)
    }

    async fn list(&self) -> Result<Vec<UnassignedFace>, PortError> {
        let rows = self.0.list(Timestamp::MIN).await.map_err(PortError::new)?;
        Ok(rows
            .into_iter()
            .map(|row| UnassignedFace {
                id: row.id,
                sighting_id: row.sighting_id,
                camera_id: row.camera_id,
                seen_at: row.seen_at,
                embedding: decode_embedding(&row.embedding).unwrap(),
            })
            .collect())
    }

    async fn thumbnail(&self, id: UnassignedFaceId) -> Result<Option<Bytes>, PortError> {
        let row = self.0.thumbnail(id, Timestamp::MIN).await;
        Ok(row.map_err(PortError::new)?.map(|(_, jpeg)| jpeg.into()))
    }
}
