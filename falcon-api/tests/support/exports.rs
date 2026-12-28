//! An in-memory [`ClipExporter`]: clips are fixed bytes, and a job is ready
//! only when the test says so. The real exporter is `falcon-live`'s, tested
//! there over stored footage; these tests are about HTTP.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{
    CameraId, ClipBody, ClipExporter, ClipRange, ExportError, ExportId, ExportJob, ExportState,
    PortError, Timelapse,
};
use jiff::{SignedDuration, Timestamp};
use parking_lot::Mutex;

/// The bytes every clip is: long enough that a download takes several
/// reads, each short on purpose.
pub fn clip_bytes() -> Bytes {
    (0..1000u32).map(|i| (i % 251) as u8).collect()
}

/// At most this many bytes per read, so delivery must ask again.
const SHORT_READ: usize = 100;

#[derive(Debug)]
struct FakeClip {
    bytes: Bytes,
    etag: String,
    filename: String,
}

#[async_trait]
impl ClipBody for FakeClip {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn etag(&self) -> &str {
        &self.etag
    }

    fn filename(&self) -> &str {
        &self.filename
    }

    async fn read(&self, first: u64, last: u64) -> Result<Bytes, PortError> {
        let first = first as usize;
        let end = (last as usize + 1).min(first + SHORT_READ);
        Ok(self.bytes.slice(first..end))
    }
}

/// See the module docs.
#[derive(Debug)]
pub struct FakeExports {
    /// Cameras with footage; any other range has none.
    footage: Mutex<HashSet<CameraId>>,
    jobs: Mutex<BTreeMap<ExportId, ExportJob>>,
    /// Jobs that may be queued at once.
    pub capacity: usize,
    /// Why every inline clip and job is refused, if it is.
    refusal: Mutex<Option<fn() -> ExportError>>,
    /// Whether the jobs cannot be read or written.
    out_of_reach: AtomicBool,
}

impl Default for FakeExports {
    fn default() -> Self {
        Self {
            footage: Mutex::default(),
            jobs: Mutex::default(),
            capacity: 4,
            refusal: Mutex::default(),
            out_of_reach: AtomicBool::default(),
        }
    }
}

impl FakeExports {
    /// Refuse every inline clip and job from now on, for `why`.
    pub fn refuse(&self, why: fn() -> ExportError) {
        *self.refusal.lock() = Some(why);
    }

    /// Fail finished job `id` for `reason` while its file is still here, as
    /// when the other servers took its running server for gone.
    pub fn lose(&self, id: ExportId, reason: &str) {
        let mut jobs = self.jobs.lock();
        let reason = reason.into();
        jobs.get_mut(&id).unwrap().state = ExportState::Failed { reason };
    }

    /// Lose the database the jobs are in.
    pub fn cut_off(&self) {
        self.out_of_reach.store(true, Ordering::Relaxed);
    }

    fn reach(&self) -> Result<(), PortError> {
        if self.out_of_reach.load(Ordering::Relaxed) {
            return Err(PortError::new(std::io::Error::other("secret-db-host")));
        }
        Ok(())
    }

    /// Give `camera` footage.
    pub fn record(&self, camera: CameraId) {
        self.footage.lock().insert(camera);
    }

    fn clip_for(&self, range: ClipRange) -> Option<Arc<FakeClip>> {
        self.footage.lock().contains(&range.camera_id).then(|| {
            Arc::new(FakeClip {
                bytes: clip_bytes(),
                etag: format!("clip-{}", range.camera_id),
                filename: format!("falcon-{}.mp4", range.camera_id),
            })
        })
    }

    /// Finish job `id` as its scan would.
    pub fn finish(&self, id: ExportId) {
        let mut jobs = self.jobs.lock();
        let job = jobs.get_mut(&id).unwrap();
        let now = Timestamp::now();
        job.state = match self.clip_for(job.range) {
            Some(clip) => ExportState::Ready {
                size_bytes: clip.len(),
            },
            None => ExportState::Failed {
                reason: "no footage in the range".into(),
            },
        };
        job.finished_at = Some(now);
        job.expires_at = Some(now + SignedDuration::from_hours(1));
    }
}

#[async_trait]
impl ClipExporter for FakeExports {
    async fn clip(&self, range: ClipRange) -> Result<Arc<dyn ClipBody>, ExportError> {
        if let Some(why) = *self.refusal.lock() {
            return Err(why());
        }
        match self.clip_for(range) {
            Some(clip) => Ok(clip),
            None => Err(ExportError::NoFootage),
        }
    }

    async fn submit(
        &self,
        owner: String,
        range: ClipRange,
        timelapse: Option<Timelapse>,
    ) -> Result<ExportJob, ExportError> {
        if let Some(why) = *self.refusal.lock() {
            return Err(why());
        }
        self.reach().map_err(ExportError::OutOfReach)?;
        let mut jobs = self.jobs.lock();
        let queued = jobs
            .values()
            .filter(|j| j.state == ExportState::Queued)
            .count();
        if queued >= self.capacity {
            return Err(ExportError::QueueFull);
        }
        let job = ExportJob {
            id: ExportId::new(),
            owner,
            range,
            timelapse,
            state: ExportState::Queued,
            created_at: Timestamp::now(),
            finished_at: None,
            expires_at: None,
        };
        jobs.insert(job.id, job.clone());
        Ok(job)
    }

    async fn job(&self, id: ExportId) -> Result<Option<ExportJob>, PortError> {
        self.reach()?;
        Ok(self.jobs.lock().get(&id).cloned())
    }

    async fn jobs(&self) -> Result<Vec<ExportJob>, PortError> {
        self.reach()?;
        Ok(self.jobs.lock().values().cloned().collect())
    }

    fn download(&self, id: ExportId) -> Option<Arc<dyn ClipBody>> {
        let job = self.jobs.lock().get(&id).cloned()?;
        // The file outlives a job that was failed from outside.
        job.finished_at?;
        let clip: Arc<dyn ClipBody> = self.clip_for(job.range)?;
        Some(clip)
    }

    fn manifest(&self, id: ExportId) -> Option<falcon_core::SignedManifest> {
        // The jobs of a camera whose range starts on the epoch are unsigned.
        let from = self.jobs.lock().get(&id)?.range.from;
        (from != Timestamp::UNIX_EPOCH).then(|| falcon_core::SignedManifest {
            manifest: format!("{{\"export\":  \"{id}\"}}"),
            public_key: "key".into(),
            signature: "signature".into(),
        })
    }

    async fn signing_key(&self) -> Result<String, PortError> {
        Ok("key".into())
    }

    async fn remove(&self, id: ExportId) -> Result<Option<ExportJob>, PortError> {
        self.reach()?;
        Ok(self.jobs.lock().remove(&id))
    }
}
