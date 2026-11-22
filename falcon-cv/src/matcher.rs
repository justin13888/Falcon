//! Cosine-similarity face matcher backed by an in-memory index that
//! mirrors `face_enrollments` from the database.

use std::sync::Arc;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use falcon_core::{FaceEnrollmentId, FaceIdentityId};
use falcon_db::{FaceEnrollment, FaceRepo};
use tracing::{debug, instrument};

use crate::error::CvError;
use crate::face::{FaceMatch, FaceMatcher, cosine_similarity};

#[derive(Clone)]
pub struct CosineFaceMatcher {
    threshold: f32,
    faces: Arc<dyn FaceRepo>,
    index: Arc<ArcSwap<Vec<IndexEntry>>>,
}

impl std::fmt::Debug for CosineFaceMatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CosineFaceMatcher")
            .field("threshold", &self.threshold)
            .field("index_size", &self.index.load().len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
struct IndexEntry {
    identity_id: FaceIdentityId,
    enrollment_id: FaceEnrollmentId,
    embedding: Vec<f32>,
}

impl CosineFaceMatcher {
    pub fn new(faces: Arc<dyn FaceRepo>, threshold: f32) -> Self {
        Self {
            threshold,
            faces,
            index: Arc::new(ArcSwap::from_pointee(Vec::new())),
        }
    }

    #[must_use]
    pub fn current_size(&self) -> usize {
        self.index.load().len()
    }
}

#[async_trait]
impl FaceMatcher for CosineFaceMatcher {
    #[instrument(skip(self, embedding), fields(dim = embedding.len()))]
    async fn match_face(&self, embedding: &[f32]) -> Result<Option<FaceMatch>, CvError> {
        let index = self.index.load();
        let mut best: Option<FaceMatch> = None;
        for entry in index.iter() {
            let sim = cosine_similarity(embedding, &entry.embedding);
            if sim < self.threshold {
                continue;
            }
            if best.as_ref().is_none_or(|m| sim > m.similarity) {
                best = Some(FaceMatch {
                    identity_id: entry.identity_id,
                    enrollment_id: entry.enrollment_id,
                    similarity: sim,
                });
            }
        }
        if let Some(m) = &best {
            debug!(identity_id = %m.identity_id, similarity = m.similarity, "face matched");
        }
        Ok(best)
    }

    #[instrument(skip(self))]
    async fn refresh(&self) -> Result<(), CvError> {
        let enrollments: Vec<FaceEnrollment> = self.faces.list_enrollments().await?;
        let entries: Vec<IndexEntry> = enrollments
            .into_iter()
            .map(|e| IndexEntry {
                identity_id: e.identity_id,
                enrollment_id: e.id,
                embedding: e.embedding,
            })
            .collect();
        debug!(loaded = entries.len(), "face matcher index refreshed");
        self.index.store(Arc::new(entries));
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::Arc;

    use falcon_core::{FaceEnrollmentId, FaceIdentityId};
    use falcon_db::{FaceEnrollment, FaceIdentity, FaceRepo, Pool, SqlxFaceRepo};
    use jiff::Timestamp;

    use super::*;

    async fn setup() -> (Arc<dyn FaceRepo>, FaceIdentityId, FaceEnrollmentId) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo: Arc<dyn FaceRepo> = Arc::new(SqlxFaceRepo::new(pool));
        let identity = FaceIdentity {
            id: FaceIdentityId::new(),
            name: "Alice".into(),
            description: None,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        };
        repo.create_identity(&identity).await.unwrap();
        let enrollment = FaceEnrollment {
            id: FaceEnrollmentId::new(),
            identity_id: identity.id,
            embedding: vec![1.0, 0.0, 0.0, 0.0],
            source_storage_key: None,
            created_at: Timestamp::now(),
        };
        repo.add_enrollment(&enrollment).await.unwrap();
        (repo, identity.id, enrollment.id)
    }

    #[tokio::test]
    async fn matches_above_threshold() {
        let (repo, identity_id, enrollment_id) = setup().await;
        let matcher = CosineFaceMatcher::new(repo, 0.9);
        matcher.refresh().await.unwrap();
        let m = matcher
            .match_face(&[1.0, 0.0, 0.0, 0.0])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(m.identity_id, identity_id);
        assert_eq!(m.enrollment_id, enrollment_id);
        assert!((m.similarity - 1.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn rejects_below_threshold() {
        let (repo, _, _) = setup().await;
        let matcher = CosineFaceMatcher::new(repo, 0.95);
        matcher.refresh().await.unwrap();
        let m = matcher.match_face(&[0.0, 1.0, 0.0, 0.0]).await.unwrap();
        assert!(m.is_none());
    }

    #[tokio::test]
    async fn empty_index_returns_none() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo: Arc<dyn FaceRepo> = Arc::new(SqlxFaceRepo::new(pool));
        let matcher = CosineFaceMatcher::new(repo, 0.5);
        matcher.refresh().await.unwrap();
        assert!(
            matcher
                .match_face(&[1.0, 0.0, 0.0, 0.0])
                .await
                .unwrap()
                .is_none()
        );
    }
}
