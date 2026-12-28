//! Signs exports (adr/0098) with a key of this installation's own, made the
//! first time it is needed and kept sealed in the database.

use std::sync::Arc;

use async_trait::async_trait;
use falcon_core::{PortError, SignedManifest};
use falcon_db::{CameraRepo, IdentityRepo, Repositories, SystemEventRepo, SystemEventSeverity};
use falcon_live::manifest::{Attestor, ClockStep, Manifest, ManifestKey, Statement};
use falcon_storage::Envelope;
use tokio::sync::OnceCell;

use crate::push_identity::sealed_key;

/// What the sealed key is bound to, so no other sealed blob passes for it.
const BINDING: &[u8] = b"export-identity\0";
/// Clock steps read at a time.
const PAGE: u32 = 200;

pub(crate) struct ExportAttestor {
    rows: Arc<dyn IdentityRepo>,
    envelope: Arc<Envelope>,
    cameras: Arc<dyn CameraRepo>,
    events: Arc<dyn SystemEventRepo>,
    key: OnceCell<ManifestKey>,
}

impl ExportAttestor {
    pub(crate) fn new(repos: &Repositories, envelope: Arc<Envelope>) -> Self {
        Self {
            rows: repos.export_identity.clone(),
            envelope,
            cameras: repos.cameras.clone(),
            events: repos.system_events.clone(),
            key: OnceCell::new(),
        }
    }

    async fn key(&self) -> Result<&ManifestKey, PortError> {
        self.key
            .get_or_try_init(|| async {
                let make = || ManifestKey::generate().map_err(PortError::new);
                let key = sealed_key(&*self.rows, &self.envelope, BINDING, make).await?;
                ManifestKey::from_pkcs8(&key).map_err(PortError::new)
            })
            .await
    }

    /// The steps of the server's clock in `statement`'s range, oldest first.
    async fn clock_steps(&self, statement: &Statement) -> Result<Vec<ClockStep>, PortError> {
        let range = statement.range;
        let mut steps = Vec::new();
        for page in 0.. {
            let component = Some("clock".to_owned());
            let events = self
                .events
                .list(Some(range.from), component, PAGE, page * PAGE)
                .await
                .map_err(PortError::new)?;
            let last = events.len() < PAGE as usize;
            steps.extend(
                events
                    .into_iter()
                    .filter(|e| e.occurred_at < range.to && e.severity != SystemEventSeverity::Info)
                    .map(|e| ClockStep {
                        at: e.occurred_at,
                        detail: e.message,
                    }),
            );
            if last {
                break;
            }
        }
        steps.reverse();
        Ok(steps)
    }
}

#[async_trait]
impl Attestor for ExportAttestor {
    async fn attest(&self, statement: Statement) -> Result<SignedManifest, PortError> {
        let camera = self.cameras.get(statement.range.camera_id).await;
        let name = camera
            .map_err(PortError::new)?
            .map_or_else(String::new, |camera| camera.name);
        let steps = self.clock_steps(&statement).await?;
        let version = env!("CARGO_PKG_VERSION").to_owned();
        let manifest = Manifest::new(statement, name, steps, version);
        self.key().await?.sign(&manifest).map_err(PortError::new)
    }

    async fn public_key(&self) -> Result<String, PortError> {
        Ok(self.key().await?.public())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::{CameraState, ClipRange, EventId};
    use falcon_db::{Camera, Pool, SystemEventRow};
    use falcon_live::manifest::{ManifestFile, verify};
    use falcon_storage::MemoryDekStore;
    use jiff::{SignedDuration, Timestamp};

    use super::*;

    #[tokio::test]
    async fn a_statement_is_completed_and_signed_with_one_lasting_key() {
        let repos = Repositories::from_pool(Pool::connect_in_memory_for_tests().await.unwrap());
        let deks = Arc::new(MemoryDekStore::default());
        let server = || {
            let envelope = testkit::envelope_over(Some([7; 32]), deks.clone());
            ExportAttestor::new(&repos, envelope)
        };
        let start: Timestamp = "2026-12-01T08:00:00Z".parse().unwrap();
        let at = |minutes| start + SignedDuration::from_mins(minutes);
        let camera = Camera {
            id: falcon_core::CameraId::new(),
            name: "Porch".into(),
            url: "rtsp://".into(),
            transport: "tcp".into(),
            state: CameraState::Disabled,
            state_detail: None,
            created_at: start,
            updated_at: start,
        };
        repos.cameras.create(&camera).await.unwrap();
        // One in the range; the rest are before it, after it, of something
        // else, or the end of one.
        for (minutes, component, severity, message) in [
            (-1, "clock", SystemEventSeverity::Warn, "before"),
            (10, "clock", SystemEventSeverity::Warn, "stepped"),
            (20, "clock", SystemEventSeverity::Info, "steady"),
            (15, "storage:writes", SystemEventSeverity::Warn, "full"),
            (61, "clock", SystemEventSeverity::Warn, "after"),
        ] {
            let event = SystemEventRow {
                id: EventId::new(),
                occurred_at: at(minutes),
                component: component.into(),
                severity,
                message: message.into(),
                details: None,
            };
            repos.system_events.record(&event).await.unwrap();
        }
        let statement = Statement {
            file: ManifestFile {
                name: "a.mp4".into(),
                size_bytes: 0,
                sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            },
            range: ClipRange {
                camera_id: camera.id,
                from: start,
                to: at(60),
            },
            timelapse: None,
            footage: Vec::new(),
        };
        let signed = server().attest(statement).await.unwrap();
        // Checked with the key another server, or this one restarted, gives.
        let key = server().public_key().await.unwrap();
        let manifest = verify(&b""[..], &signed, &key).unwrap();
        assert_eq!(manifest.camera.name, "Porch");
        let steps: Vec<_> = manifest
            .clock_steps
            .iter()
            .map(|s| (s.at, &*s.detail))
            .collect();
        assert_eq!(steps, [(at(10), "stepped")]);
    }
}
