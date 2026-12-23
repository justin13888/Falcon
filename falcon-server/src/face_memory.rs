//! Where the faces of people not recognised are kept (adr/0074): the
//! [`FaceMemory`] port over the `unassigned_faces` table, each face sealed
//! under its camera's data key, whether or not footage is encrypted.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{
    Clock, FaceConfig, FaceMemory, GracefulShutdown, PortError, UnassignedFace, UnassignedFaceId,
    spawn_supervised,
};
use falcon_db::{
    DbError, UnassignedFaceRepo, UnassignedFaceRow, decode_embedding, encode_embedding,
};
use falcon_storage::{EncryptionError, Envelope, KeyScope};
use jiff::Timestamp;
use tokio::task::JoinHandle;
use tracing::{info, warn};

/// How often faces past their time are deleted. Reads leave them out at once.
const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// The kept faces, under one generation's settings.
pub(crate) struct SealedFaces {
    rows: Arc<dyn UnassignedFaceRepo>,
    envelope: Arc<Envelope>,
    clock: Arc<dyn Clock>,
    enabled: bool,
    retention: Duration,
    max_faces: u32,
}

/// What a sealed blob is bound to, so that one cannot be passed off as
/// another face's, or an embedding as an image.
fn binding(id: UnassignedFaceId, part: &str) -> Vec<u8> {
    format!("unassigned-face\0{id}\0{part}").into_bytes()
}

const EMBEDDING: &str = "embedding";
const THUMBNAIL: &str = "thumbnail";

impl SealedFaces {
    pub(crate) fn new(
        rows: Arc<dyn UnassignedFaceRepo>,
        envelope: Arc<Envelope>,
        clock: Arc<dyn Clock>,
        config: &FaceConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            rows,
            envelope,
            clock,
            enabled: config.memory_enabled,
            retention: config.memory_retention,
            max_faces: config.memory_max_faces,
        })
    }

    /// The memory analysis keeps faces in; `None` while it is off.
    pub(crate) fn for_analysis(self: &Arc<Self>) -> Option<Arc<dyn FaceMemory>> {
        self.enabled.then(|| Arc::clone(self) as _)
    }

    /// Faces seen before this have expired: all of them while the memory is
    /// off.
    fn cutoff(&self) -> Timestamp {
        if !self.enabled {
            return Timestamp::MAX;
        }
        self.clock
            .now()
            .checked_sub(self.retention)
            .unwrap_or(Timestamp::MIN)
    }

    /// Delete what has expired and the oldest beyond the cap: everything
    /// while the memory is off.
    async fn sweep(&self) -> Result<u64, DbError> {
        let keep = if self.enabled { self.max_faces } else { 0 };
        self.rows.trim(self.cutoff(), keep).await
    }

    /// Sweep now and every [`SWEEP_INTERVAL`] until shutdown, supervised.
    pub(crate) fn spawn_sweep(self: &Arc<Self>, shutdown: &GracefulShutdown) -> JoinHandle<()> {
        let (faces, cancel) = (Arc::clone(self), shutdown.child_token());
        spawn_supervised("face-memory-sweep", shutdown.clone(), move || {
            let (faces, cancel) = (faces.clone(), cancel.clone());
            async move {
                if faces.enabled
                    && let Err(e) = faces.envelope.check_key().await
                {
                    warn!(error = %e,
                        "face.memory_enabled is set but the master key cannot be read; no face \
                         is kept until it can");
                }
                let mut interval = tokio::time::interval(SWEEP_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        _ = interval.tick() => match faces.sweep().await {
                            Ok(0) => {}
                            Ok(deleted) => info!(deleted, "unassigned faces deleted"),
                            Err(e) => warn!(error = %e, "unassigned faces not swept; retrying"),
                        },
                    }
                }
            }
        })
    }

    async fn open(&self, row: &UnassignedFaceRow) -> Result<UnassignedFace, PortError> {
        let bytes = self
            .envelope
            .open(
                KeyScope::Camera(row.camera_id),
                &row.embedding,
                &binding(row.id, EMBEDDING),
            )
            .await
            .map_err(PortError::new)?;
        Ok(UnassignedFace {
            id: row.id,
            sighting_id: row.sighting_id,
            camera_id: row.camera_id,
            seen_at: row.seen_at,
            embedding: decode_embedding(&bytes)
                .map_err(|e| PortError::new(std::io::Error::other(e.to_string())))?,
        })
    }
}

#[async_trait]
impl FaceMemory for SealedFaces {
    async fn remember(&self, face: &UnassignedFace, jpeg: Bytes) -> Result<(), PortError> {
        if !self.enabled {
            return Ok(());
        }
        let seal = async |plaintext: &[u8], part| -> Result<Vec<u8>, EncryptionError> {
            let scope = KeyScope::Camera(face.camera_id);
            self.envelope
                .seal(scope, plaintext, &binding(face.id, part))
                .await
        };
        let embedding = seal(&encode_embedding(&face.embedding), EMBEDDING)
            .await
            .map_err(PortError::new)?;
        let thumbnail = seal(&jpeg, THUMBNAIL).await.map_err(PortError::new)?;
        let row = UnassignedFaceRow {
            id: face.id,
            sighting_id: face.sighting_id,
            camera_id: face.camera_id,
            seen_at: face.seen_at,
            embedding,
        };
        self.rows
            .insert(&row, &thumbnail)
            .await
            .map_err(PortError::new)?;
        // The cap holds after every insert, not only at the next sweep.
        self.sweep().await.map_err(PortError::new)?;
        Ok(())
    }

    async fn list(&self) -> Result<Vec<UnassignedFace>, PortError> {
        let rows = self
            .rows
            .list(self.cutoff())
            .await
            .map_err(PortError::new)?;
        if !rows.is_empty() {
            // Without the key every face would fail, and an empty list would
            // say there are none.
            self.envelope.check_key().await.map_err(PortError::new)?;
        }
        let mut faces = Vec::with_capacity(rows.len());
        for row in rows {
            match self.open(&row).await {
                Ok(face) => faces.push(face),
                Err(e) => warn!(face_id = %row.id, error = %e, "a kept face cannot be read"),
            }
        }
        Ok(faces)
    }

    async fn thumbnail(&self, id: UnassignedFaceId) -> Result<Option<Bytes>, PortError> {
        let row = self
            .rows
            .thumbnail(id, self.cutoff())
            .await
            .map_err(PortError::new)?;
        let Some((camera_id, sealed)) = row else {
            return Ok(None);
        };
        self.envelope
            .open(
                KeyScope::Camera(camera_id),
                &sealed,
                &binding(id, THUMBNAIL),
            )
            .await
            .map(|jpeg| Some(jpeg.into()))
            .map_err(PortError::new)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::{CameraId, FaceSightingId};
    use falcon_storage::MemoryDekStore;
    use testkit::{TestClock, TestInfra};

    use super::*;

    const KEY: [u8; 32] = [7; 32];
    const JPEG: &[u8] = b"\xff\xd8 a face";
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    struct Rig {
        infra: TestInfra,
        camera: CameraId,
        clock: TestClock,
        envelope: Arc<Envelope>,
    }

    impl Rig {
        async fn new(key: Option<[u8; 32]>) -> Self {
            let infra = TestInfra::new().await.unwrap();
            Self {
                camera: infra.insert_camera("porch").await.unwrap(),
                infra,
                clock: TestClock::new(),
                envelope: testkit::envelope_over(key, Arc::new(MemoryDekStore::default())),
            }
        }

        fn faces(&self, enabled: bool, max_faces: u32) -> Arc<SealedFaces> {
            SealedFaces::new(
                self.infra.repos.unassigned_faces.clone(),
                self.envelope.clone(),
                self.clock.shared(),
                &FaceConfig {
                    memory_enabled: enabled,
                    memory_max_faces: max_faces,
                    ..FaceConfig::default()
                },
            )
        }

        fn face(&self) -> UnassignedFace {
            UnassignedFace {
                id: UnassignedFaceId::new(),
                sighting_id: FaceSightingId::new(),
                camera_id: self.camera,
                seen_at: self.clock.now(),
                embedding: vec![0.25, -0.5, 0.75],
            }
        }

        async fn stored(&self) -> Vec<UnassignedFaceRow> {
            let rows = &self.infra.repos.unassigned_faces;
            rows.list(Timestamp::MIN).await.unwrap()
        }
    }

    /// Neither the embedding nor the picture is in the database in the
    /// clear, and one cannot stand in for the other.
    #[tokio::test]
    async fn a_kept_face_is_sealed_and_opens_again() {
        let rig = Rig::new(Some(KEY)).await;
        let faces = rig.faces(true, 10);
        let face = rig.face();
        faces
            .remember(&face, Bytes::from_static(JPEG))
            .await
            .unwrap();

        let rows = rig.stored().await;
        let sealed = &rows.first().unwrap().embedding;
        let plain = encode_embedding(&face.embedding);
        assert!(!sealed.windows(plain.len()).any(|w| w == plain));
        let (_, picture) = rig
            .infra
            .repos
            .unassigned_faces
            .thumbnail(face.id, Timestamp::MIN)
            .await
            .unwrap()
            .unwrap();
        assert!(!picture.windows(JPEG.len()).any(|w| w == JPEG));

        assert_eq!(faces.list().await.unwrap(), [face.clone()]);
        assert_eq!(faces.thumbnail(face.id).await.unwrap().unwrap(), JPEG);

        // The picture stored as another face's embedding does not open.
        let swapped = UnassignedFaceRow {
            id: UnassignedFaceId::new(),
            embedding: picture,
            ..rows.first().unwrap().clone()
        };
        let table = &rig.infra.repos.unassigned_faces;
        table.insert(&swapped, b"").await.unwrap();
        assert_eq!(faces.list().await.unwrap(), [face]);
        assert!(faces.thumbnail(swapped.id).await.is_err());
    }

    /// adr/0074: without a master key nothing is kept, sealed or not.
    #[tokio::test]
    async fn without_a_master_key_nothing_is_kept() {
        let rig = Rig::new(None).await;
        let faces = rig.faces(true, 10);
        let kept = faces.remember(&rig.face(), Bytes::from_static(JPEG)).await;
        assert!(kept.is_err());
        assert!(rig.stored().await.is_empty());
    }

    /// The cap holds at once, by dropping the oldest; age drops the rest.
    #[tokio::test]
    async fn kept_faces_are_capped_and_expire() {
        let rig = Rig::new(Some(KEY)).await;
        let faces = rig.faces(true, 2);
        let mut ids = Vec::new();
        for _ in 0..3 {
            let face = rig.face();
            faces
                .remember(&face, Bytes::from_static(JPEG))
                .await
                .unwrap();
            ids.insert(0, face.id);
            rig.clock.advance(DAY);
        }
        let listed = async || -> Vec<_> {
            let faces = faces.list().await.unwrap();
            faces.into_iter().map(|f| f.id).collect()
        };
        assert_eq!(listed().await, ids[..2]);

        // The newest was seen a day ago and the other two, of the 7 kept.
        rig.clock.advance(5 * DAY + Duration::from_secs(1));
        assert_eq!(listed().await, ids[..1], "gone from lists before the sweep");
        assert_eq!(faces.thumbnail(ids[1]).await.unwrap(), None);
        assert_eq!(rig.stored().await.len(), 2);
        assert_eq!(faces.sweep().await.unwrap(), 1);
        assert_eq!(rig.stored().await.len(), 1);
    }

    /// adr/0074: opting out forgets, and keeps nothing more.
    #[tokio::test]
    async fn turning_the_memory_off_deletes_what_it_kept() {
        let rig = Rig::new(Some(KEY)).await;
        let on = rig.faces(true, 10);
        assert!(on.for_analysis().is_some());
        on.remember(&rig.face(), Bytes::from_static(JPEG))
            .await
            .unwrap();

        let off = rig.faces(false, 10);
        assert!(off.for_analysis().is_none());
        assert!(off.list().await.unwrap().is_empty());
        let shutdown = GracefulShutdown::new();
        let sweep = off.spawn_sweep(&shutdown);
        // The first sweep is at the start.
        tokio::time::timeout(Duration::from_secs(10), async {
            while !rig.stored().await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        shutdown.trigger();
        sweep.await.unwrap();
        off.remember(&rig.face(), Bytes::from_static(JPEG))
            .await
            .unwrap();
        assert!(rig.stored().await.is_empty());
    }
}
