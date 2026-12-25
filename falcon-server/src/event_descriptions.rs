//! Events described in a sentence (adr/0083): what the model says of each
//! review item's thumbnail, kept in the `still_descriptions` table and
//! sealed under the camera's data key whenever footage is.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{
    CameraId, EncryptionConfig, EventDescriptions, GracefulShutdown, PortError, ReviewItemId,
    StillId, StillRow, StillStore,
};
use falcon_db::{DbError, DescriptionRepo, Repositories, StillDescription, ThumbnailCursor};
use falcon_storage::{EncryptionError, Envelope, KeyScope};
use falcon_vision::{CvError, Describer};
use tokio::task::JoinHandle;
use tracing::warn;

use crate::cluster::Cluster;
use crate::thumbnail_worker::{Outcome, ThumbnailWork};

/// The descriptions in `repos` and, with a `model`, the worker that adds to
/// them until `shutdown`, while `cluster` has this server lead. Together, so
/// there is no model that describes nothing. What is stored from now on is
/// sealed when `encryption` is on.
pub(crate) fn start(
    model: Option<Arc<dyn Describer>>,
    repos: &Repositories,
    stills: Arc<dyn StillStore>,
    envelope: Arc<Envelope>,
    encryption: &EncryptionConfig,
    cluster: &Arc<Cluster>,
    shutdown: &GracefulShutdown,
) -> (Arc<SealedDescriptions>, Option<JoinHandle<()>>) {
    let descriptions =
        SealedDescriptions::new(repos.descriptions.clone(), envelope, encryption.enabled);
    let worker = model.map(|model| {
        let describer = Arc::new(EventDescriber {
            model,
            descriptions: descriptions.clone(),
            stills,
        });
        describer.spawn_worker(cluster, shutdown)
    });
    (descriptions, worker)
}

/// The descriptions there are. They are read whether or not new ones are
/// being written.
pub(crate) struct SealedDescriptions {
    rows: Arc<dyn DescriptionRepo>,
    envelope: Arc<Envelope>,
    /// Whether what is stored from now on is sealed.
    seal: bool,
}

/// What a sealed description is bound to, so that one cannot be passed off
/// as another thumbnail's.
fn binding(still: StillId) -> Vec<u8> {
    format!("still-description\0{still}").into_bytes()
}

impl SealedDescriptions {
    fn new(rows: Arc<dyn DescriptionRepo>, envelope: Arc<Envelope>, seal: bool) -> Arc<Self> {
        Arc::new(Self {
            rows,
            envelope,
            seal,
        })
    }

    /// `text` as it is stored.
    async fn close(
        &self,
        still: StillId,
        camera: CameraId,
        text: String,
    ) -> Result<Vec<u8>, EncryptionError> {
        if !self.seal {
            return Ok(text.into_bytes());
        }
        self.envelope
            .seal(KeyScope::Camera(camera), text.as_bytes(), &binding(still))
            .await
    }

    /// The text of `row`, sealed or not: encryption may have been turned on
    /// or off since.
    async fn open(&self, row: StillDescription) -> Result<String, PortError> {
        let text = if Envelope::is_sealed(&row.description) {
            self.envelope
                .open(
                    KeyScope::Camera(row.camera_id),
                    &row.description,
                    &binding(row.still_id),
                )
                .await
                .map_err(PortError::new)?
                .to_vec()
        } else {
            row.description
        };
        String::from_utf8(text).map_err(PortError::new)
    }
}

#[async_trait]
impl EventDescriptions for SealedDescriptions {
    async fn of(&self, items: &[ReviewItemId]) -> Result<HashMap<ReviewItemId, String>, PortError> {
        let rows = self.rows.for_items(items).await.map_err(PortError::new)?;
        let mut texts = HashMap::with_capacity(rows.len());
        let mut unread = 0_u32;
        for row in rows {
            let (item, still) = (row.review_item_id, row.still_id);
            match self.open(row).await {
                Ok(text) => {
                    texts.insert(item, text);
                }
                Err(e) => {
                    if unread == 0 {
                        warn!(%still, error = %e,
                            "an event's description cannot be read; it is shown without one");
                    }
                    unread += 1;
                }
            }
        }
        if unread > 1 {
            warn!(unread, "descriptions of events that cannot be read");
        }
        Ok(texts)
    }
}

/// Describes every review item that has no description.
struct EventDescriber {
    model: Arc<dyn Describer>,
    descriptions: Arc<SealedDescriptions>,
    stills: Arc<dyn StillStore>,
}

#[async_trait]
impl ThumbnailWork for EventDescriber {
    const TASK: &'static str = "event-describer";
    const COUNTER: &'static str = "falcon_descriptions_total";

    fn stills(&self) -> &dyn StillStore {
        self.stills.as_ref()
    }

    async fn list_missing(
        &self,
        after: Option<ThumbnailCursor>,
        limit: u32,
    ) -> Result<Vec<StillRow>, DbError> {
        self.descriptions.rows.list_missing(after, limit).await
    }

    async fn make(&self, still: &StillRow, jpeg: Bytes) -> Result<Outcome, PortError> {
        let (outcome, text) = match self.model.describe(jpeg).await {
            Ok(Some(text)) => ("described", Some(text)),
            Ok(None) => ("nothing", None),
            Err(e @ CvError::Image(_)) => {
                warn!(still = %still.id, error = %e,
                    "a thumbnail does not decode, so its event has no description");
                ("undecodable", None)
            }
            Err(e) => return Err(PortError::new(e)),
        };
        let stored = match text {
            Some(text) => Some(
                self.descriptions
                    .close(still.id, still.camera_id, text)
                    .await
                    .map_err(PortError::new)?,
            ),
            None => None,
        };
        let kept = self
            .descriptions
            .rows
            .put(still.id, stored)
            .await
            .map_err(PortError::new)?;
        Ok(if kept {
            Outcome::Stored(outcome)
        } else {
            Outcome::Gone
        })
    }
}
