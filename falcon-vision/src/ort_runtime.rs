//! ONNX Runtime availability preflight.
//!
//! `ort` is built with `load-dynamic` (workspace manifest), so it resolves
//! `libonnxruntime.so` with `dlopen` the first time an ORT API is touched.
//! That path has **no error return**: `ort` panics inside `lib_handle()` when
//! the library cannot be loaded, and the release profile sets
//! `panic = "abort"` — so a missing runtime aborts the process outright,
//! with no typed error, no `SystemHealth` transition, and no graceful
//! shutdown. The one honest log line an operator would get is a panic
//! message naming a path.
//!
//! This module closes that hole by checking the library is present *before*
//! any ORT session is constructed, and turning its absence into an ordinary
//! [`CvError`] that the composition root aborts on cleanly, naming the
//! remedy. It deliberately mirrors the staged host-prerequisite check in
//! [`crate::decoder::nvdec`]: same `LD_LIBRARY_PATH`-plus-standard-dirs
//! search, same injectable paths so the failure is unit-testable on a
//! machine that does have the runtime installed.
//!
//! It is a *presence* check, not a load: performing a real `dlopen` would
//! need `unsafe`, which is forbidden workspace-wide (philosophy.md T2). A
//! present-but-unloadable library (wrong architecture, missing transitive
//! dependency) still reaches `ort` and still panics; what this rules out is
//! the overwhelmingly common case of the library simply not being there.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::error::CvError;

/// The library name `ort` dlopens on Linux when `ORT_DYLIB_PATH` is unset,
/// pinned to match `ort`'s own default so the preflight and the real load
/// never disagree about what they are looking for.
const DEFAULT_DYLIB_NAME: &str = "libonnxruntime.so";

/// Directories searched for the runtime in addition to `LD_LIBRARY_PATH`.
/// Mirrors where distro packages and the container image place it.
const ORT_LIBRARY_DIRS: [&str; 6] = [
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib64",
    "/lib64",
    "/usr/lib",
    "/lib/x86_64-linux-gnu",
    "/usr/local/lib",
];

/// Resolves the ONNX Runtime shared library the way `ort` will, so a missing
/// runtime is reported before `ort` can abort the process over it.
#[derive(Debug, Clone)]
pub struct OrtRuntimeProbe {
    /// The value of `ORT_DYLIB_PATH`, if set to a non-empty string. `ort`
    /// treats an empty value as unset; so does this.
    dylib_path: Option<PathBuf>,
    /// Directory holding the running executable. `ort` resolves a relative
    /// dylib name against it before falling back to the loader search path.
    executable_dir: Option<PathBuf>,
    library_search_dirs: Vec<PathBuf>,
}

impl Default for OrtRuntimeProbe {
    fn default() -> Self {
        let mut dirs: Vec<PathBuf> = std::env::var("LD_LIBRARY_PATH")
            .map(|raw| std::env::split_paths(&raw).collect())
            .unwrap_or_default();
        dirs.extend(ORT_LIBRARY_DIRS.iter().map(PathBuf::from));
        Self {
            dylib_path: std::env::var("ORT_DYLIB_PATH")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            executable_dir: std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf)),
            library_search_dirs: dirs,
        }
    }
}

impl OrtRuntimeProbe {
    /// Probe against explicit paths — the unit-test constructor, so both the
    /// found and the missing outcome are exercised regardless of what the
    /// host running the tests happens to have installed.
    #[must_use]
    pub fn with_paths(
        dylib_path: Option<PathBuf>,
        executable_dir: Option<PathBuf>,
        library_search_dirs: Vec<PathBuf>,
    ) -> Self {
        Self {
            dylib_path,
            executable_dir,
            library_search_dirs,
        }
    }

    /// The library `ort` would attempt to load: `ORT_DYLIB_PATH` when set,
    /// otherwise the platform default name.
    fn requested(&self) -> PathBuf {
        self.dylib_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DYLIB_NAME))
    }

    /// Locate the runtime, or explain precisely where it was looked for.
    ///
    /// # Errors
    ///
    /// [`CvError::OrtRuntimeMissing`] when no matching library is found. The
    /// message is operator-facing and names the remedy.
    pub fn check(&self) -> Result<PathBuf, CvError> {
        let requested = self.requested();

        // An absolute ORT_DYLIB_PATH is exact: `ort` loads that file or
        // panics. There is nothing to search, so say so plainly rather than
        // listing directories that were never consulted.
        if requested.is_absolute() {
            return if requested.is_file() {
                Ok(requested)
            } else {
                Err(CvError::OrtRuntimeMissing {
                    requested: requested.display().to_string(),
                    searched: "ORT_DYLIB_PATH is absolute; no search was performed".to_owned(),
                })
            };
        }

        // Relative: `ort` tries the executable's directory first, then hands
        // the bare name to the dynamic loader.
        if let Some(found) = self
            .executable_dir
            .as_deref()
            .map(|dir| dir.join(&requested))
            .filter(|p| p.is_file())
        {
            return Ok(found);
        }
        if let Some(found) = self
            .library_search_dirs
            .iter()
            .map(|dir| dir.join(&requested))
            .find(|p| p.is_file())
        {
            return Ok(found);
        }

        Err(CvError::OrtRuntimeMissing {
            requested: requested.display().to_string(),
            searched: self.describe_search(),
        })
    }

    fn describe_search(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(dir) = self.executable_dir.as_deref() {
            parts.push(dir.display().to_string());
        }
        parts.extend(
            self.library_search_dirs
                .iter()
                .map(|d| d.display().to_string()),
        );
        parts.join(", ")
    }
}

/// Assert the ONNX Runtime is loadable before any ORT-backed component is
/// constructed. Call this on the path that is about to build a real ORT
/// session — never unconditionally, because a deployment with no models
/// runs stub implementations and must not be made to depend on a runtime it
/// never touches.
///
/// # Errors
///
/// [`CvError::OrtRuntimeMissing`] when the runtime cannot be found.
pub fn ensure_ort_runtime() -> Result<PathBuf, CvError> {
    OrtRuntimeProbe::default().check()
}

/// The process-wide ONNX Runtime environment every session is built under.
///
/// `ort` 2.0.0-rc.15 takes the environment explicitly when a session is
/// built, where earlier releases created a default one on first use. This
/// builds that same default once and hands out the shared handle, so every
/// model shares one environment exactly as before.
///
/// # Errors
///
/// [`CvError::Ort`] when ONNX Runtime refuses to create the environment.
pub(crate) fn ort_environment() -> Result<&'static ort::environment::Environment, CvError> {
    static ENVIRONMENT: OnceLock<ort::environment::Environment> = OnceLock::new();
    if let Some(environment) = ENVIRONMENT.get() {
        return Ok(environment);
    }
    // Two threads may both get here; ONNX Runtime's environment is a
    // process singleton, so the loser's handle refers to the same one and
    // is simply dropped.
    let environment = ort::init().build()?;
    Ok(ENVIRONMENT.get_or_init(|| environment))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_dylib_path_that_exists_is_accepted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lib = dir.path().join("libonnxruntime.so");
        std::fs::write(&lib, b"not really a library").expect("write");

        let probe = OrtRuntimeProbe::with_paths(Some(lib.clone()), None, vec![]);
        assert_eq!(probe.check().expect("should resolve"), lib);
    }

    #[test]
    fn absolute_dylib_path_that_is_missing_reports_no_search() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lib = dir.path().join("libonnxruntime.so");

        let probe = OrtRuntimeProbe::with_paths(Some(lib), None, vec![]);
        let err = probe.check().expect_err("must not resolve");
        let msg = err.to_string();
        assert!(msg.contains("no search was performed"), "got: {msg}");
    }

    #[test]
    fn relative_name_resolves_next_to_the_executable_first() {
        let exe_dir = tempfile::tempdir().expect("tempdir");
        let other = tempfile::tempdir().expect("tempdir");
        let beside_exe = exe_dir.path().join(DEFAULT_DYLIB_NAME);
        std::fs::write(&beside_exe, b"lib").expect("write");
        std::fs::write(other.path().join(DEFAULT_DYLIB_NAME), b"lib").expect("write");

        let probe = OrtRuntimeProbe::with_paths(
            None,
            Some(exe_dir.path().to_path_buf()),
            vec![other.path().to_path_buf()],
        );
        assert_eq!(probe.check().expect("should resolve"), beside_exe);
    }

    #[test]
    fn relative_name_falls_back_to_the_search_dirs() {
        let exe_dir = tempfile::tempdir().expect("tempdir");
        let libs = tempfile::tempdir().expect("tempdir");
        let in_search_dir = libs.path().join(DEFAULT_DYLIB_NAME);
        std::fs::write(&in_search_dir, b"lib").expect("write");

        let probe = OrtRuntimeProbe::with_paths(
            None,
            Some(exe_dir.path().to_path_buf()),
            vec![libs.path().to_path_buf()],
        );
        assert_eq!(probe.check().expect("should resolve"), in_search_dir);
    }

    #[test]
    fn missing_runtime_names_every_directory_searched() {
        let exe_dir = tempfile::tempdir().expect("tempdir");
        let libs = tempfile::tempdir().expect("tempdir");

        let probe = OrtRuntimeProbe::with_paths(
            None,
            Some(exe_dir.path().to_path_buf()),
            vec![libs.path().to_path_buf()],
        );
        let msg = probe.check().expect_err("must not resolve").to_string();
        assert!(
            msg.contains(&exe_dir.path().display().to_string()),
            "got: {msg}"
        );
        assert!(
            msg.contains(&libs.path().display().to_string()),
            "got: {msg}"
        );
        assert!(msg.contains(DEFAULT_DYLIB_NAME), "got: {msg}");
    }

    /// A directory holding only soname-versioned files does not satisfy
    /// `ort`, which dlopens the bare name — so the preflight must not accept
    /// it either, or it would wave through a deployment that still aborts.
    #[test]
    fn versioned_soname_alone_does_not_satisfy_the_bare_name() {
        let libs = tempfile::tempdir().expect("tempdir");
        std::fs::write(libs.path().join("libonnxruntime.so.1.22.0"), b"lib").expect("write");

        let probe = OrtRuntimeProbe::with_paths(None, None, vec![libs.path().to_path_buf()]);
        assert!(probe.check().is_err());
    }

    #[test]
    fn empty_dylib_path_env_is_treated_as_unset() {
        // `ort` filters an empty ORT_DYLIB_PATH back to the default name;
        // constructing the probe with `None` is the same state, and this
        // pins that the default name is what gets searched for.
        let probe = OrtRuntimeProbe::with_paths(None, None, vec![]);
        assert_eq!(probe.requested(), PathBuf::from(DEFAULT_DYLIB_NAME));
    }
}
