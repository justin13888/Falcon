//! Disk-space monitoring for filesystem storage roots.
//!
//! A [`DiskMonitor`] samples `statvfs` for every configured filesystem
//! backend root, publishes the `falcon_storage_disk_available_bytes` /
//! `falcon_storage_disk_used_ratio` gauges, and shows the disk footage is stored
//! on to the retention sweeper, which evicts from it
//! ([storage/interface](../../docs/storage/interface.md)). The gauges are the
//! alert channel; `/readyz` never checks disk (adr/0017). The monitor never
//! blocks or fails a write.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use metrics::gauge;
use tracing::warn;

/// A filesystem's size and free space at a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskSpace {
    pub total_bytes: u64,
    /// Free to an unprivileged process; what `root` reserves counts as used.
    pub available_bytes: u64,
}

/// One storage root's latest sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskUsage {
    pub root: PathBuf,
    /// The space, or why it could not be read.
    pub space: Result<DiskSpace, String>,
}

/// Samples free space under each filesystem storage root and holds the latest
/// result for the readiness probe. Constructed by the composition root only
/// when at least one filesystem backend is configured; S3/memory backends have
/// no local medium to watch.
#[derive(Debug)]
pub struct DiskMonitor {
    roots: Vec<PathBuf>,
    min_free_bytes: u64,
    /// What eviction last said it keeps free, `min_free_bytes` until then.
    evict_below: AtomicU64,
    state: Mutex<Vec<Result<DiskSpace, String>>>,
}

impl DiskMonitor {
    /// Build a monitor over `roots` with the readiness watermark
    /// `min_free_bytes`, taking an initial sample so the very first readiness
    /// probe already sees real numbers.
    #[must_use]
    pub fn new(roots: Vec<PathBuf>, min_free_bytes: u64) -> Self {
        let monitor = Self {
            state: Mutex::new(vec![Err("not sampled yet".into()); roots.len()]),
            roots,
            min_free_bytes,
            evict_below: AtomicU64::new(min_free_bytes),
        };
        monitor.sample();
        monitor
    }

    /// Sample every root once, updating the gauges and the stored state.
    /// Cheap (one `statvfs` per root); scheduled every 60 s by the supervised
    /// `disk-monitor` task in the composition root.
    pub fn sample(&self) {
        let samples: Vec<_> = self.roots.iter().map(|root| sample_root(root)).collect();
        if let Ok(mut state) = self.state.lock() {
            *state = samples;
        }
    }

    /// Every root's latest sample, in the order the roots were given. Never
    /// touches the disk, so a dying one cannot stall the caller.
    #[must_use]
    pub fn usage(&self) -> Vec<DiskUsage> {
        let Ok(state) = self.state.lock() else {
            return Vec::new();
        };
        self.roots
            .iter()
            .zip(state.iter())
            .map(|(root, space)| DiskUsage {
                root: root.clone(),
                space: space.clone(),
            })
            .collect()
    }

    /// The disk under `root`, for eviction. Only the root footage is written
    /// to belongs here: deleting footage need free nothing on the others
    /// (adr/0065). `None` when `root` is not monitored.
    #[must_use]
    pub fn pressure(self: &Arc<Self>, root: &Path) -> Option<Arc<dyn DiskPressure>> {
        let index = self.roots.iter().position(|r| r == root)?;
        Some(Arc::new(RootPressure {
            monitor: self.clone(),
            index,
        }))
    }

    /// The free space below which footage is evicted: what
    /// [`DiskPressure::evicts_below`] was last told, or
    /// `storage.disk_min_free_bytes` while eviction is off.
    #[must_use]
    pub fn watermark_bytes(&self) -> u64 {
        self.evict_below.load(Ordering::Relaxed)
    }

    /// Watermark check: `Err(detail)` when any root is below the watermark or
    /// could not be sampled at all.
    pub fn check(&self) -> Result<(), String> {
        let state = self
            .state
            .lock()
            .map_err(|_| "disk monitor state poisoned".to_string())?;
        for (root, sample) in self.roots.iter().zip(state.iter()) {
            match sample {
                Ok(space) if space.available_bytes < self.min_free_bytes => {
                    return Err(format!(
                        "{} has {} bytes free, below the {} watermark \
                         (storage.disk_min_free_bytes)",
                        root.display(),
                        space.available_bytes,
                        self.min_free_bytes
                    ));
                }
                Err(detail) => {
                    return Err(format!("statvfs {} failed: {detail}", root.display()));
                }
                Ok(_) => {}
            }
        }
        Ok(())
    }
}

/// `statvfs` one root, publishing its gauges. The root may not exist yet (the
/// filesystem backend creates directories lazily on first write), so the
/// nearest existing ancestor is sampled instead — it lives on the same
/// filesystem the root will be created on.
fn sample_root(root: &Path) -> Result<DiskSpace, String> {
    let probe = nearest_existing_ancestor(root);
    match rustix::fs::statvfs(&probe) {
        Ok(vfs) => {
            let available = vfs.f_bavail.saturating_mul(vfs.f_frsize);
            let total = vfs.f_blocks.saturating_mul(vfs.f_frsize);
            #[allow(clippy::cast_precision_loss)]
            let used_ratio = if total == 0 {
                0.0
            } else {
                1.0 - (available as f64 / total as f64)
            };
            let label = root.display().to_string();
            #[allow(clippy::cast_precision_loss)]
            gauge!("falcon_storage_disk_available_bytes", "root" => label.clone())
                .set(available as f64);
            gauge!("falcon_storage_disk_used_ratio", "root" => label).set(used_ratio);
            Ok(DiskSpace {
                total_bytes: total,
                available_bytes: available,
            })
        }
        Err(e) => {
            warn!(root = %root.display(), probe = %probe.display(), error = %e, "statvfs failed");
            Err(e.to_string())
        }
    }
}

/// The disk footage is stored on, as the eviction loop sees it
/// ([stream/retention](../../docs/stream/retention.md) eviction): its free
/// space, plus the ability to take a fresh sample after deleting data.
/// Trait-shaped so eviction is testable with a fake.
pub trait DiskPressure: Send + Sync + 'static {
    /// Available bytes at the latest sample. `None` when it failed —
    /// callers must treat unknown pressure as "do nothing", never as
    /// "evict".
    fn free_bytes(&self) -> Option<u64>;

    /// Take a fresh sample (one `statvfs` — cheap, but a dying disk may
    /// stall; eviction calls this between small delete batches).
    fn resample(&self);

    /// Told at each check the free space below which footage is evicted,
    /// which follows the cameras' write rate (adr/0065).
    fn evicts_below(&self, bytes: u64);
}

/// One root of a [`DiskMonitor`], from [`DiskMonitor::pressure`].
#[derive(Debug)]
struct RootPressure {
    monitor: Arc<DiskMonitor>,
    index: usize,
}

impl DiskPressure for RootPressure {
    fn free_bytes(&self) -> Option<u64> {
        let state = self.monitor.state.lock().ok()?;
        let space = state.get(self.index)?.as_ref().ok()?;
        Some(space.available_bytes)
    }

    fn resample(&self) {
        let Some(root) = self.monitor.roots.get(self.index) else {
            return;
        };
        let sample = sample_root(root);
        if let Ok(mut state) = self.monitor.state.lock()
            && let Some(slot) = state.get_mut(self.index)
        {
            *slot = sample;
        }
    }

    fn evicts_below(&self, bytes: u64) {
        self.monitor.evict_below.store(bytes, Ordering::Relaxed);
    }
}

/// Walk up from `path` to the first component that exists, falling back to
/// `/`. Never fails: `/` always exists.
fn nearest_existing_ancestor(path: &Path) -> PathBuf {
    let mut current = path;
    loop {
        if current.exists() {
            return current.to_path_buf();
        }
        match current.parent() {
            Some(parent) if parent.as_os_str().is_empty() => return PathBuf::from("."),
            Some(parent) => current = parent,
            None => return PathBuf::from("/"),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn zero_watermark_is_always_ready() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = DiskMonitor::new(vec![dir.path().to_path_buf()], 0);
        assert!(monitor.check().is_ok());
    }

    #[test]
    fn absurd_watermark_degrades_readiness() {
        let dir = tempfile::tempdir().unwrap();
        let monitor = DiskMonitor::new(vec![dir.path().to_path_buf()], u64::MAX);
        let detail = monitor.check().unwrap_err();
        assert!(
            detail.contains("disk_min_free_bytes"),
            "detail names the config key: {detail}"
        );
    }

    #[test]
    fn usage_names_every_root_with_its_space() {
        let dir = tempfile::tempdir().unwrap();
        let roots = vec![dir.path().to_path_buf(), dir.path().join("replica")];
        let monitor = Arc::new(DiskMonitor::new(roots.clone(), 42));
        assert_eq!(monitor.watermark_bytes(), 42);
        monitor.pressure(dir.path()).unwrap().evicts_below(43);
        assert_eq!(monitor.watermark_bytes(), 43);
        let usage = monitor.usage();
        assert_eq!(
            usage.iter().map(|u| u.root.clone()).collect::<Vec<_>>(),
            roots
        );
        for disk in usage {
            let space = disk.space.unwrap();
            assert!(space.total_bytes > 0);
            assert!(space.available_bytes <= space.total_bytes);
        }
    }

    /// Eviction reads the one disk it is given: neither a fuller nor an
    /// unreadable one beside it changes what it sees.
    #[test]
    fn pressure_is_of_the_one_root() {
        let dir = tempfile::tempdir().unwrap();
        let roots: Vec<_> = ["primary", "fallback", "replica"]
            .iter()
            .map(|name| dir.path().join(name))
            .collect();
        let monitor = Arc::new(DiskMonitor::new(roots.clone(), 0));
        let space = |available_bytes| {
            Ok(DiskSpace {
                total_bytes: 1_000,
                available_bytes,
            })
        };
        let state = vec![space(500), space(0), Err("gone".into())];
        *monitor.state.lock().unwrap() = state.clone();
        let of = |root: &Path| monitor.pressure(root).unwrap();
        assert_eq!(of(&roots[0]).free_bytes(), Some(500));
        assert_eq!(of(&roots[1]).free_bytes(), Some(0));
        assert_eq!(of(&roots[2]).free_bytes(), None);
        assert!(monitor.pressure(dir.path()).is_none(), "not monitored");

        of(&roots[0]).resample();
        let now = monitor.state.lock().unwrap().clone();
        assert_ne!(now[0], state[0], "sampled again");
        assert_eq!(now[1..], state[1..], "the others are left as they were");
    }

    #[test]
    fn missing_root_samples_nearest_existing_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not/created/yet");
        let monitor = DiskMonitor::new(vec![missing], 0);
        // The root does not exist, but its ancestor tempdir does — the sample
        // must succeed against the same filesystem.
        assert!(monitor.check().is_ok());
    }

    #[test]
    fn relative_missing_path_falls_back_to_cwd() {
        assert_eq!(
            nearest_existing_ancestor(Path::new("no-such-dir-xyz/sub")),
            PathBuf::from(".")
        );
    }
}
