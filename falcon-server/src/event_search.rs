//! Events searched in words (adr/0081): what CLIP made of each thumbnail,
//! kept in the `still_embeddings` table, sealed under the camera's data key
//! whenever footage is, and ranked by how near it lies to a text.

#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_api::{EventMatch, EventQuery, EventSearcher};
use falcon_core::{CameraId, GracefulShutdown, PortError, StillId, StillRow, StillStore};
use falcon_db::{
    DbError, EmbeddingFilter, EmbeddingRepo, Repositories, StillEmbedding, StillRepo,
    ThumbnailCursor, decode_embedding, encode_embedding,
};
use falcon_storage::{EncryptionError, Envelope, KeyScope};
use falcon_vision::{ClipEmbedder, CvError};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tracing::warn;

use crate::cluster::Cluster;
use crate::thumbnail_worker::{Outcome, ThumbnailWork};

/// Embeddings a search reads at a time.
const PAGE: u32 = 512;

/// The thumbnails' embeddings, under one generation's models.
pub(crate) struct EventSearch {
    clip: Arc<dyn ClipEmbedder>,
    embeddings: Arc<dyn EmbeddingRepo>,
    rows: Arc<dyn StillRepo>,
    stills: Arc<dyn StillStore>,
    envelope: Arc<Envelope>,
    /// Whether what is stored from now on is sealed.
    seal: bool,
    /// One search at a time: each reads every embedding it may rank.
    turn: Semaphore,
}

impl EventSearch {
    /// Search over `repos`, and the worker that embeds what it searches
    /// until `shutdown`, while `cluster` has this server lead. Together, so
    /// there is no search whose thumbnails nothing embeds.
    pub(crate) fn start(
        clip: Arc<dyn ClipEmbedder>,
        repos: &Repositories,
        stills: Arc<dyn StillStore>,
        envelope: Arc<Envelope>,
        seal: bool,
        cluster: &Arc<Cluster>,
        shutdown: &GracefulShutdown,
    ) -> (Arc<Self>, JoinHandle<()>) {
        let search = Self::new(clip, repos, stills, envelope, seal);
        let worker = search.spawn_worker(cluster, shutdown);
        (search, worker)
    }

    fn new(
        clip: Arc<dyn ClipEmbedder>,
        repos: &Repositories,
        stills: Arc<dyn StillStore>,
        envelope: Arc<Envelope>,
        seal: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            clip,
            embeddings: repos.embeddings.clone(),
            rows: repos.stills.clone(),
            stills,
            envelope,
            seal,
            turn: Semaphore::new(1),
        })
    }

    /// What a sealed embedding is bound to, so that one cannot be passed
    /// off as another thumbnail's, or as another model's.
    fn binding(&self, still: StillId) -> Vec<u8> {
        format!("still-embedding\0{still}\0{}", self.clip.model_id()).into_bytes()
    }

    /// `embedding` as it is stored.
    async fn close(
        &self,
        still: StillId,
        camera: CameraId,
        embedding: &[f32],
    ) -> Result<Vec<u8>, EncryptionError> {
        let bytes = encode_embedding(embedding);
        if !self.seal {
            return Ok(bytes);
        }
        self.envelope
            .seal(KeyScope::Camera(camera), &bytes, &self.binding(still))
            .await
    }

    /// The `len` values stored in `row`. Encryption may have been turned on
    /// or off since, so it is the size that tells whether they are sealed.
    async fn open(&self, row: &StillEmbedding, len: usize) -> Result<Vec<f32>, PortError> {
        let plain = len.saturating_mul(size_of::<f32>());
        let values = if row.embedding.len() == plain {
            decode_embedding(&row.embedding)
        } else {
            let bytes = self
                .envelope
                .open(
                    KeyScope::Camera(row.camera_id),
                    &row.embedding,
                    &self.binding(row.still_id),
                )
                .await
                .map_err(PortError::new)?;
            decode_embedding(&bytes)
        }
        .map_err(|e| PortError::new(std::io::Error::other(e)))?;
        if values.len() != len {
            return Err(PortError::new(std::io::Error::other(format!(
                "an embedding of {} values, not {len}",
                values.len()
            ))));
        }
        Ok(values)
    }
}

/// Embeds what has no embedding by this model.
#[async_trait]
impl ThumbnailWork for EventSearch {
    const TASK: &'static str = "event-search-embedder";
    const COUNTER: &'static str = "falcon_search_thumbnails_total";

    fn stills(&self) -> &dyn StillStore {
        self.stills.as_ref()
    }

    async fn list_missing(
        &self,
        after: Option<ThumbnailCursor>,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        self.embeddings
            .list_missing(self.clip.model_id(), after, limit)
            .await
    }

    async fn make(&self, still: &StillRow, jpeg: Bytes) -> Result<Outcome, PortError> {
        let (outcome, embedding) = match self.clip.embed_image(jpeg).await {
            Ok(values) => {
                let bytes = self
                    .close(still.id, still.camera_id, &values)
                    .await
                    .map_err(PortError::new)?;
                ("embedded", Some(bytes))
            }
            Err(e @ CvError::Image(_)) => {
                warn!(still = %still.id, error = %e,
                    "a thumbnail does not decode, so no search will find it");
                ("undecodable", None)
            }
            Err(e) => return Err(PortError::new(e)),
        };
        let stored = self
            .embeddings
            .put(still.id, self.clip.model_id(), embedding)
            .await
            .map_err(PortError::new)?;
        Ok(if stored {
            Outcome::Stored(outcome)
        } else {
            Outcome::Gone
        })
    }
}

/// The cosine similarity of two vectors of unit length.
fn similarity(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

#[async_trait]
impl EventSearcher for EventSearch {
    async fn search(&self, query: &EventQuery) -> Result<Vec<EventMatch>, PortError> {
        let _turn = self.turn.acquire().await.map_err(PortError::new)?;
        let wanted = self
            .clip
            .embed_text(&query.text)
            .await
            .map_err(PortError::new)?;
        let filter = EmbeddingFilter {
            cameras: query.cameras.clone(),
            since: query.since,
            until: query.until,
        };
        let limit = usize::try_from(query.limit).unwrap_or(usize::MAX);
        let mut best: Vec<(f32, StillId)> = Vec::new();
        let mut unread = 0_u64;
        let mut after = None;
        loop {
            let page = self
                .embeddings
                .list(self.clip.model_id(), &filter, after, PAGE)
                .await
                .map_err(PortError::new)?;
            let Some(last) = page.last() else { break };
            after = Some(last.into());
            for row in &page {
                match self.open(row, wanted.len()).await {
                    Ok(values) => best.push((similarity(&wanted, &values), row.still_id)),
                    Err(e) => {
                        if unread == 0 {
                            warn!(still = %row.still_id, error = %e,
                                "a thumbnail's embedding cannot be read; the search leaves it out");
                        }
                        unread += 1;
                    }
                }
            }
            // Stable, so of two that match alike the newer stays first.
            best.sort_by(|(a, _), (b, _)| b.total_cmp(a));
            best.truncate(limit);
        }
        if unread > 1 {
            warn!(unread, "embeddings a search could not read");
        }
        let mut matches = Vec::with_capacity(best.len());
        for (score, id) in best {
            // One retention deleted meanwhile is left out.
            if let Some(still) = self.rows.get(id).await.map_err(PortError::new)? {
                matches.push(EventMatch { score, still });
            }
        }
        Ok(matches)
    }
}
