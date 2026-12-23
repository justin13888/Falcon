//! Disk-space monitoring for filesystem storage roots.
//!
//! A [`DiskMonitor`] samples `statvfs` for every configured filesystem
//! backend root, publishes the `falcon_storage_disk_available_bytes` /
//! `falcon_storage_disk_used_ratio` gauges, and reports pressure against the
//! `storage.disk_min_free_bytes` watermark to the retention sweeper
//! ([storage/interface](../../docs/storage/interface.md)). The gauges are the
//! alert channel; `/readyz` never checks disk (adr/0017). The monitor never
//! blocks or fails a write.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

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

/// The disks as the eviction loop sees them
/// ([stream/retention](../../docs/stream/retention.md) eviction): the
/// current worst-case free space across roots, plus the ability to take a
/// fresh sample after deleting data. Trait-shaped so eviction is testable
/// with a fake.
pub trait DiskPressure: Send + Sync + 'static {
    /// Minimum available bytes across all roots from the latest sample.
    /// `None` when no root has a successful sample — callers must treat
    /// unknown pressure as "do nothing", never as "evict".
    fn min_free_bytes(&self) -> Option<u64>;

    /// Take a fresh sample (one `statvfs` per root — cheap, but a dying
    /// disk may stall; eviction calls this between small delete batches).
    fn resample(&self);

    /// Told at each check the free space below which footage is evicted,
    /// which follows the cameras' write rate (adr/0065).
    fn evicts_below(&self, bytes: u64);
}

impl DiskPressure for DiskMonitor {
    fn min_free_bytes(&self) -> Option<u64> {
        let state = self.state.lock().ok()?;
        state
            .iter()
            .map(|s| s.as_ref().ok().map(|space| space.available_bytes))
            .collect::<Option<Vec<u64>>>()?
            .into_iter()
            .min()
    }

    fn resample(&self) {
        self.sample();
    }

    fn evicts_below(&self, bytes: u64) {
        self.evict_below.store(bytes, Ordering::Relaxed);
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
#[allow(clippy::unwrap_used)]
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
        let monitor = DiskMonitor::new(roots.clone(), 42);
        assert_eq!(monitor.watermark_bytes(), 42);
        monitor.evicts_below(43);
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
