//! Cosine-similarity face matcher backed by an in-memory index that
//! mirrors `face_enrollments` from the database.

use std::sync::Arc;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use falcon_core::{FaceEnrollment, FaceEnrollmentId, FaceGallery, FaceIdentityId};
use tracing::{debug, instrument};

use crate::error::CvError;
use crate::face::{FaceMatch, FaceMatcher, FaceVerdict, cosine_similarity};

/// How alike two embeddings must be for what (adr/0074). All are cosine
/// similarities.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MatchRules {
    /// Least similarity to an enrolled person that can name them.
    pub threshold: f32,
    /// How much more alike they must be than the next-best person.
    pub margin: f32,
    /// Below this similarity to everyone the face is a stranger's. Never
    /// above `threshold` in effect.
    pub unknown_below: f32,
}

impl Default for MatchRules {
    fn default() -> Self {
        Self {
            threshold: 0.55,
            margin: 0.1,
            unknown_below: 0.3,
        }
    }
}

#[derive(Clone)]
pub struct CosineFaceMatcher {
    rules: MatchRules,
    faces: Arc<dyn FaceGallery>,
    index: Arc<ArcSwap<Vec<IndexEntry>>>,
}

impl std::fmt::Debug for CosineFaceMatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CosineFaceMatcher")
            .field("rules", &self.rules)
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
    pub fn new(faces: Arc<dyn FaceGallery>, rules: MatchRules) -> Self {
        Self {
            rules,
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
    async fn match_face(&self, embedding: &[f32]) -> Result<FaceVerdict, CvError> {
        // Neither has a direction to compare.
        if embedding.iter().any(|v| !v.is_finite()) || embedding.iter().all(|v| *v == 0.0) {
            return Ok(FaceVerdict::Unsure);
        }
        let index = self.index.load();
        // The enrollment most like the face, and the similarity of the most
        // alike one that is not the same person's.
        let mut best: Option<FaceMatch> = None;
        let mut next_best = f32::NEG_INFINITY;
        for entry in index.iter() {
            let similarity = cosine_similarity(embedding, &entry.embedding);
            match &mut best {
                Some(b) if b.identity_id == entry.identity_id => {
                    if similarity > b.similarity {
                        b.enrollment_id = entry.enrollment_id;
                        b.similarity = similarity;
                    }
                }
                Some(b) if similarity <= b.similarity => next_best = next_best.max(similarity),
                _ => {
                    if let Some(b) = &best {
                        next_best = b.similarity;
                    }
                    best = Some(FaceMatch {
                        identity_id: entry.identity_id,
                        enrollment_id: entry.enrollment_id,
                        similarity,
                    });
                }
            }
        }
        let MatchRules {
            threshold,
            margin,
            unknown_below,
        } = self.rules;
        Ok(match best {
            None => FaceVerdict::Stranger,
            Some(b) if b.similarity < unknown_below.min(threshold) => FaceVerdict::Stranger,
            Some(b) if b.similarity >= threshold && b.similarity - next_best >= margin => {
                debug!(identity_id = %b.identity_id, similarity = b.similarity, "face matched");
                FaceVerdict::Match(b)
            }
            Some(_) => FaceVerdict::Unsure,
        })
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

    use falcon_core::{FaceEnrollmentId, FaceIdentity, FaceIdentityId};
    use falcon_db::{FaceRepo, Pool, Repositories};
    use jiff::Timestamp;
    use proptest::prelude::*;

    use super::*;

    fn at(threshold: f32) -> MatchRules {
        MatchRules {
            threshold,
            ..MatchRules::default()
        }
    }

    async fn setup() -> (Arc<Repositories>, FaceIdentityId, FaceEnrollmentId) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repos = Arc::new(Repositories::from_pool(pool));
        let repo: Arc<dyn FaceRepo> = repos.faces.clone();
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
        (repos, identity.id, enrollment.id)
    }

    #[tokio::test]
    async fn matches_above_threshold() {
        let (repo, identity_id, enrollment_id) = setup().await;
        let matcher = CosineFaceMatcher::new(repo, at(0.9));
        matcher.refresh().await.unwrap();
        let m = matcher
            .match_face(&[1.0, 0.0, 0.0, 0.0])
            .await
            .unwrap()
            .matched()
            .unwrap();
        assert_eq!(m.identity_id, identity_id);
        assert_eq!(m.enrollment_id, enrollment_id);
        assert!((m.similarity - 1.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn rejects_below_threshold() {
        let (repo, _, _) = setup().await;
        let matcher = CosineFaceMatcher::new(repo, at(0.95));
        matcher.refresh().await.unwrap();
        let m = matcher.match_face(&[0.0, 1.0, 0.0, 0.0]).await.unwrap();
        assert_eq!(m, FaceVerdict::Stranger);
    }

    #[tokio::test]
    async fn an_empty_index_knows_nobody() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let matcher = CosineFaceMatcher::new(Arc::new(Repositories::from_pool(pool)), at(0.5));
        matcher.refresh().await.unwrap();
        assert_eq!(
            matcher.match_face(&[1.0, 0.0, 0.0, 0.0]).await.unwrap(),
            FaceVerdict::Stranger
        );
    }

    /// A gallery in memory, one identity per inner list.
    fn gallery(people: &[Vec<Vec<f32>>]) -> (Arc<dyn FaceGallery>, Vec<FaceIdentityId>) {
        let ids: Vec<_> = people.iter().map(|_| FaceIdentityId::new()).collect();
        let rows: Vec<_> = ids
            .iter()
            .zip(people)
            .flat_map(|(id, faces)| {
                faces.iter().map(|embedding| FaceEnrollment {
                    id: FaceEnrollmentId::new(),
                    identity_id: *id,
                    embedding: embedding.clone(),
                    source_storage_key: None,
                    created_at: Timestamp::now(),
                })
            })
            .collect();
        let mut gallery = falcon_core::MockFaceGallery::new();
        gallery
            .expect_list_enrollments()
            .returning(move || Ok(rows.clone()));
        (Arc::new(gallery), ids)
    }

    /// Two people about as alike to the face: neither is named.
    #[tokio::test]
    async fn a_lookalike_leaves_the_face_unnamed() {
        let alice = vec![vec![1.0, 0.0]];
        let twin = vec![vec![0.995, 0.0999]];
        let (both, _) = gallery(&[alice.clone(), twin]);
        let matcher = CosineFaceMatcher::new(both, MatchRules::default());
        matcher.refresh().await.unwrap();
        assert_eq!(
            matcher.match_face(&[1.0, 0.0]).await.unwrap(),
            FaceVerdict::Unsure
        );
        // Two photos of one person are no rivals.
        let (one, ids) = gallery(&[vec![alice[0].clone(), vec![0.995, 0.0999]]]);
        let matcher = CosineFaceMatcher::new(one, MatchRules::default());
        matcher.refresh().await.unwrap();
        let found = matcher.match_face(&[1.0, 0.0]).await.unwrap().matched();
        assert_eq!(found.unwrap().identity_id, ids[0]);
    }

    /// A gallery that is slow to read, as during an enrollment.
    struct SlowGallery(tokio::sync::Semaphore);

    #[async_trait]
    impl FaceGallery for SlowGallery {
        async fn list_enrollments(&self) -> Result<Vec<FaceEnrollment>, falcon_core::PortError> {
            let _ = self.0.acquire().await;
            Ok(Vec::new())
        }
        async fn get_identity(
            &self,
            _: FaceIdentityId,
        ) -> Result<Option<FaceIdentity>, falcon_core::PortError> {
            Ok(None)
        }
    }

    /// Issue 79: enrolling refreshes the index beside matching, which goes
    /// on over the old one however long that takes.
    #[tokio::test]
    async fn matching_goes_on_during_a_refresh() {
        let slow = Arc::new(SlowGallery(tokio::sync::Semaphore::new(0)));
        let matcher = CosineFaceMatcher::new(slow.clone(), MatchRules::default());
        let refresh = matcher.refresh();
        tokio::pin!(refresh);
        assert!(futures::poll!(&mut refresh).is_pending());
        assert_eq!(
            matcher.match_face(&[1.0, 0.0]).await.unwrap(),
            FaceVerdict::Stranger
        );
        assert!(futures::poll!(&mut refresh).is_pending());
        slow.0.add_permits(1);
        refresh.await.unwrap();
    }

    #[tokio::test]
    async fn an_embedding_without_a_direction_says_nothing() {
        let (faces, _) = gallery(&[vec![vec![1.0, 0.0]]]);
        let matcher = CosineFaceMatcher::new(faces, MatchRules::default());
        matcher.refresh().await.unwrap();
        for face in [[0.0, 0.0], [f32::NAN, 1.0]] {
            assert_eq!(
                matcher.match_face(&face).await.unwrap(),
                FaceVerdict::Unsure
            );
        }
    }

    fn vector() -> impl Strategy<Value = Vec<f32>> {
        prop::collection::vec(-1.0f32..1.0, 3).prop_filter("a direction", |v| {
            v.iter().map(|x| x * x).sum::<f32>() > 0.01
        })
    }

    proptest! {
        /// The verdict is what ranking each person by their best enrollment
        /// gives, whatever order the enrollments come in.
        #[test]
        fn the_verdict_ranks_people_not_enrollments(
            people in prop::collection::vec(prop::collection::vec(vector(), 1..4), 0..5),
            face in vector(),
            threshold in 0.0f32..1.0, margin in 0.0f32..0.5, unknown_below in 0.0f32..1.0,
        ) {
            let rules = MatchRules { threshold, margin, unknown_below };
            let (faces, ids) = gallery(&people);
            let verdict = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async {
                    let matcher = CosineFaceMatcher::new(faces, rules);
                    matcher.refresh().await.unwrap();
                    matcher.match_face(&face).await.unwrap()
                });
            let mut ranked: Vec<_> = people
                .iter()
                .zip(&ids)
                .map(|(own, id)| {
                    let best = own.iter().map(|e| cosine_similarity(&face, e));
                    (best.fold(f32::NEG_INFINITY, f32::max), *id)
                })
                .collect();
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
            let first = ranked.first().copied();
            let lead = first.map(|f| f.0 - ranked.get(1).map_or(f32::NEG_INFINITY, |s| s.0));
            match verdict {
                FaceVerdict::Match(m) => {
                    prop_assert_eq!(Some((m.similarity, m.identity_id)), first);
                    prop_assert!(m.similarity >= threshold && lead.unwrap() >= margin);
                }
                FaceVerdict::Stranger => {
                    prop_assert!(first.is_none_or(|f| f.0 < unknown_below && f.0 < threshold));
                }
                FaceVerdict::Unsure => {
                    let (similarity, _) = first.unwrap();
                    prop_assert!(similarity >= unknown_below.min(threshold));
                    prop_assert!(similarity < threshold || lead.unwrap() < margin);
                }
            }
        }
    }
}
