//! Face detection, embedding, and matching traits.
//!
//! Each is independently mockable so the pipeline can be unit-tested
//! end-to-end with stubs.

use async_trait::async_trait;
use image::DynamicImage;

use crate::detector::BoundingBox;
use crate::error::CvError;

/// Detection of a face in an image. Embeddings are computed by the embedder
/// in a separate step so detection can run at a faster cadence than
/// embedding.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceDetection {
    pub bbox: BoundingBox,
    pub confidence: f32,
    /// The standard 5-point landmark set (left eye, right eye, nose tip, left
    /// mouth corner, right mouth corner) in source-image pixels, produced by
    /// the detector's landmark head. [`align_face`](crate::align_face) cuts
    /// the crop to embed from them; a face without them (`None`, from a model
    /// with no landmark head) is not embedded.
    pub landmarks: Option<[[f32; 2]; 5]>,
}

/// 512-dim ArcFace-style embedding.
pub type FaceEmbedding = Vec<f32>;

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait FaceDetector: Send + Sync + 'static {
    async fn detect_faces(&self, image: DynamicImage) -> Result<Vec<FaceDetection>, CvError>;
    fn name(&self) -> &'static str;
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait FaceEmbedder: Send + Sync + 'static {
    /// Compute an embedding for a face crop cut by
    /// [`align_face`](crate::align_face).
    async fn embed(&self, face_crop: DynamicImage) -> Result<FaceEmbedding, CvError>;
    /// Length of the embeddings this embedder produces.
    fn dimension(&self) -> usize;
    fn name(&self) -> &'static str;
}

/// Result of a face match attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceMatch {
    pub identity_id: falcon_core::FaceIdentityId,
    pub enrollment_id: falcon_core::FaceEnrollmentId,
    pub similarity: f32,
}

/// What one frame's embedding says about whose face it is (adr/0074).
#[derive(Debug, Clone, PartialEq)]
pub enum FaceVerdict {
    /// Alike enough to one enrolled person, and clearly more than to anyone
    /// else.
    Match(FaceMatch),
    /// Like nobody enrolled.
    Stranger,
    /// Somewhat like someone, about as like two people, or not comparable.
    Unsure,
}

impl FaceVerdict {
    /// The match, when there is one.
    #[must_use]
    pub fn matched(self) -> Option<FaceMatch> {
        match self {
            Self::Match(found) => Some(found),
            Self::Stranger | Self::Unsure => None,
        }
    }
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait FaceMatcher: Send + Sync + 'static {
    /// Compare `embedding` with everyone enrolled.
    async fn match_face(&self, embedding: &[f32]) -> Result<FaceVerdict, CvError>;

    /// Refresh the in-memory index from the database. Called on enrollment
    /// changes or on a periodic interval by the scheduler.
    async fn refresh(&self) -> Result<(), CvError>;
}

// ---------------------------------------------------------------------------
// Stub impls for tests.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct StubFaceDetector {
    pub faces: Vec<FaceDetection>,
}

#[async_trait]
impl FaceDetector for StubFaceDetector {
    async fn detect_faces(&self, _image: DynamicImage) -> Result<Vec<FaceDetection>, CvError> {
        Ok(self.faces.clone())
    }
    fn name(&self) -> &'static str {
        "stub"
    }
}

#[derive(Debug, Clone)]
pub struct StubFaceEmbedder {
    pub embedding: FaceEmbedding,
}

impl StubFaceEmbedder {
    /// Build a stub with a constant embedding of `dim` zero floats.
    #[must_use]
    pub fn zeros(dim: usize) -> Self {
        Self {
            embedding: vec![0.0; dim],
        }
    }

    /// Build a stub with a normalized one-hot embedding (`1.0` at `index`).
    #[must_use]
    pub fn one_hot(dim: usize, index: usize) -> Self {
        let mut v = vec![0.0; dim];
        if index < dim {
            // Use index access only after bounds check; safe even under
            // clippy::indexing_slicing.
            #[allow(clippy::indexing_slicing)]
            {
                v[index] = 1.0;
            }
        }
        Self { embedding: v }
    }
}

#[async_trait]
impl FaceEmbedder for StubFaceEmbedder {
    async fn embed(&self, _face_crop: DynamicImage) -> Result<FaceEmbedding, CvError> {
        Ok(self.embedding.clone())
    }
    fn dimension(&self) -> usize {
        self.embedding.len()
    }
    fn name(&self) -> &'static str {
        "stub"
    }
}

/// Cosine similarity between two equal-length f32 vectors. Returns 0.0 if
/// either is the zero vector.
#[must_use]
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na <= 0.0 || nb <= 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn cosine_similarity_identity_is_one() {
        let v = vec![1.0, 2.0, 3.0, 4.0];
        assert!((cosine_similarity(&v, &v) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn cosine_similarity_orthogonal_is_zero() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        assert!((cosine_similarity(&a, &b)).abs() < 1e-6);
    }

    #[test]
    fn cosine_similarity_zero_input_is_zero() {
        let z = vec![0.0; 4];
        let v = vec![1.0, 2.0, 3.0, 4.0];
        assert_eq!(cosine_similarity(&z, &v), 0.0);
    }

    #[tokio::test]
    async fn stub_embedder_returns_fixed_vector() {
        let e = StubFaceEmbedder::one_hot(4, 2);
        assert_eq!(e.dimension(), 4);
        let img = image::DynamicImage::new_rgb8(8, 8);
        let out = e.embed(img).await.unwrap();
        assert_eq!(out, vec![0.0, 0.0, 1.0, 0.0]);
    }
}
