//! NVDEC (GPU) keyframe decode backend and its startup capability probe.
//!
//! Mechanism (cv/pipeline.md D8): everything here is **runtime dynamic
//! loading** — the `nvdec` cargo feature pulls in `cudarc` with
//! `dynamic-loading`, which dlopens `libcuda` when the probe runs. There is
//! deliberately no link-time CUDA dependency, so the workspace compiles and
//! tests identically on CUDA-less machines and
//! `cargo check --workspace --all-features` never needs an SDK.
//!
//! The probe is staged so its failure reason names the *first* missing
//! prerequisite (build → kernel driver → driver library → device → decode
//! session), which is exactly the string the composition root puts in the
//! fallback `WARN` and the `cv:decode` degradation detail
//! (server/wiring.md step 7a).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use image::DynamicImage;

use super::{KeyframeCodec, KeyframeDecoder};
use crate::error::CvError;

/// A live NVDEC decode engine, produced only by a successful
/// [`NvdecProbe::probe`]. The indirection is the seam between the
/// backend-selection machinery (pure, fully unit-tested) and the
/// driver-touching decode session (exercisable only on GPU hardware).
pub trait NvdecEngine: Send + Sync + 'static {
    /// Decode one complete Annex-B keyframe access unit to RGB on the GPU
    /// and copy the surface back to host memory (cv/pipeline.md
    /// `NvdecDecoder`). Synchronous and CPU/GPU-bound; [`NvdecDecoder`]
    /// runs it on `spawn_blocking`.
    fn decode_keyframe(&self, keyframe: &[u8]) -> Result<DynamicImage, CvError>;

    /// Human-readable device/session description for the startup log line
    /// (e.g. device name and driver version).
    fn describe(&self) -> String;
}

/// Startup NVDEC capability probe (cv/pipeline.md Backend selection,
/// server/wiring.md step 7a). `Ok` yields the engine the [`NvdecDecoder`]
/// will decode through; `Err` carries the concrete, operator-actionable
/// reason the composition root must surface (loud `WARN` under `auto`,
/// startup abort under `nvdec`).
pub trait NvdecProbe: Send + Sync {
    fn probe(&self) -> Result<Arc<dyn NvdecEngine>, NvdecProbeError>;
}

/// The probe stage that failed — ordered, so the reason always names the
/// *first* missing prerequisite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvdecProbeStage {
    /// NVDEC support is not compiled into this binary (`nvdec` cargo
    /// feature, enabled by the CUDA image build).
    Build,
    /// The NVIDIA kernel driver is not loaded on this host.
    KernelDriver,
    /// The CUDA userspace driver library (`libcuda`) is not discoverable.
    DriverLibrary,
    /// CUDA driver initialization / device enumeration failed.
    Device,
    /// A decoder session could not be established.
    Session,
}

impl NvdecProbeStage {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::KernelDriver => "kernel-driver",
            Self::DriverLibrary => "driver-library",
            Self::Device => "device",
            Self::Session => "session",
        }
    }
}

/// Why the NVDEC probe failed. `Display` is the operator-facing string used
/// verbatim in the fallback `WARN`, the `cv:decode` degradation detail, and
/// the `decode.backend = "nvdec"` startup abort.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("nvdec probe failed at stage `{}`: {reason}", stage.as_str())]
pub struct NvdecProbeError {
    pub stage: NvdecProbeStage,
    pub reason: String,
}

impl NvdecProbeError {
    #[must_use]
    pub fn new(stage: NvdecProbeStage, reason: impl Into<String>) -> Self {
        Self {
            stage,
            reason: reason.into(),
        }
    }
}

/// Presence of this file means the NVIDIA kernel driver is loaded. Inside a
/// container it is visible whenever the host kernel runs the driver, because
/// `/proc/driver` reflects the kernel, not the mount namespace.
const NVIDIA_PROC_DRIVER_VERSION: &str = "/proc/driver/nvidia/version";

/// Directories searched for `libcuda.so*` in addition to `LD_LIBRARY_PATH`.
/// Mirrors where distro packages and the NVIDIA Container Toolkit place the
/// userspace driver. The guard exists because the dlopen layer underneath
/// the probe treats a missing library as fatal rather than reporting it; a
/// library in an exotic location is reachable via `LD_LIBRARY_PATH`.
const CUDA_LIBRARY_DIRS: [&str; 9] = [
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib64",
    "/lib64",
    "/usr/lib",
    "/lib/x86_64-linux-gnu",
    "/usr/local/cuda/lib64",
    "/opt/cuda/lib64",
    "/usr/local/nvidia/lib64",
    "/usr/local/nvidia/lib",
];

/// The production [`NvdecProbe`]: staged runtime discovery of a usable NVDEC
/// decode path. Paths are injectable so every failure stage is unit-testable
/// on a GPU-less machine.
#[derive(Debug, Clone)]
pub struct RuntimeNvdecProbe {
    proc_driver_version: PathBuf,
    library_search_dirs: Vec<PathBuf>,
}

impl Default for RuntimeNvdecProbe {
    fn default() -> Self {
        let mut dirs: Vec<PathBuf> = std::env::var("LD_LIBRARY_PATH")
            .map(|raw| std::env::split_paths(&raw).collect())
            .unwrap_or_default();
        dirs.extend(CUDA_LIBRARY_DIRS.iter().map(PathBuf::from));
        Self {
            proc_driver_version: PathBuf::from(NVIDIA_PROC_DRIVER_VERSION),
            library_search_dirs: dirs,
        }
    }
}

impl RuntimeNvdecProbe {
    /// Probe against explicit paths — the unit-test constructor.
    #[must_use]
    pub fn with_paths(
        proc_driver_version: impl Into<PathBuf>,
        library_search_dirs: Vec<PathBuf>,
    ) -> Self {
        Self {
            proc_driver_version: proc_driver_version.into(),
            library_search_dirs,
        }
    }

    /// Stages 2–3: NVIDIA kernel driver loaded, CUDA userspace driver
    /// library discoverable. Returns the library path found. Public so the
    /// host checks stay unit-testable on machines where the later
    /// driver-touching stages cannot run.
    pub fn check_host_prerequisites(&self) -> Result<PathBuf, NvdecProbeError> {
        if !self.proc_driver_version.exists() {
            return Err(NvdecProbeError::new(
                NvdecProbeStage::KernelDriver,
                format!(
                    "NVIDIA kernel driver not loaded ({} absent); install the host driver, and \
                     for containers run the CUDA image with the NVIDIA Container Toolkit and a \
                     GPU device reservation (operations/deployment.md)",
                    self.proc_driver_version.display()
                ),
            ));
        }
        self.find_cuda_driver_library().ok_or_else(|| {
            NvdecProbeError::new(
                NvdecProbeStage::DriverLibrary,
                "CUDA driver library (libcuda.so) not found in LD_LIBRARY_PATH or standard \
                 driver directories; the kernel driver is loaded but the userspace driver is \
                 missing — in containers this means the NVIDIA Container Toolkit did not \
                 inject the driver libraries (operations/deployment.md)",
            )
        })
    }

    fn find_cuda_driver_library(&self) -> Option<PathBuf> {
        self.library_search_dirs
            .iter()
            .find_map(|dir| find_libcuda_in(dir))
    }
}

fn find_libcuda_in(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name == "libcuda.so" || name.starts_with("libcuda.so."))
        })
}

impl NvdecProbe for RuntimeNvdecProbe {
    #[cfg(not(feature = "nvdec"))]
    fn probe(&self) -> Result<Arc<dyn NvdecEngine>, NvdecProbeError> {
        Err(NvdecProbeError::new(
            NvdecProbeStage::Build,
            "NVDEC support is not compiled into this binary; run the CUDA image variant \
             (falcon:<version>-cuda, built with the `cuda` cargo feature — \
             operations/deployment.md), or set decode.backend = \"cpu\" to silence the probe",
        ))
    }

    #[cfg(feature = "nvdec")]
    fn probe(&self) -> Result<Arc<dyn NvdecEngine>, NvdecProbeError> {
        let _libcuda = self.check_host_prerequisites()?;
        // Stage 4 — a real capability check, not a file check: initialize the
        // CUDA driver (dlopen + cuInit) and create/tear down a context on
        // device 0. The host-prerequisite stages above guarantee libcuda is
        // present before cudarc's loader — which treats a missing library as
        // fatal — is ever invoked.
        let context = cudarc::driver::CudaContext::new(0).map_err(|e| {
            NvdecProbeError::new(
                NvdecProbeStage::Device,
                format!("CUDA driver init / device 0 context creation failed: {e}"),
            )
        })?;
        let device = context
            .name()
            .unwrap_or_else(|_| "unknown CUDA device".to_owned());
        drop(context);
        // Stage 5 — open an NVDEC decode session. This build carries no
        // session engine: the binding to use has not been decided yet
        // (cv/pipeline.md D8 records the open survey and the three real
        // blockers — build-time SDK headers against the CUDA-less
        // `--all-features` invariant, supply-chain confidence, and no GPU
        // to verify against). Deliberately NOT "no binding exists": that
        // S62-era claim was over-general and is withdrawn in D8. The probe
        // reports the gap so `auto` falls back loudly, `nvdec` aborts
        // startup, and NVDEC is never selected while it could not decode.
        Err(NvdecProbeError::new(
            NvdecProbeStage::Session,
            format!(
                "CUDA driver and device 0 (\"{device}\") are usable, but this build carries no \
                 NVDEC (nvcuvid) decode-session engine: the decode binding is an undecided \
                 design question, not a missing capability (cv/pipeline.md D8, V4)"
            ),
        ))
    }
}

/// Production GPU keyframe decoder (cv/pipeline.md `NvdecDecoder`).
/// Constructed only from the engine a successful [`NvdecProbe::probe`]
/// returned, so a process can never hold an `NvdecDecoder` whose device was
/// not actually verified at startup. `name()` = `"nvdec"` — the
/// `falcon_cv_decode_backend_active` / `falcon_cv_decode_seconds` label.
pub struct NvdecDecoder {
    engine: Arc<dyn NvdecEngine>,
}

impl std::fmt::Debug for NvdecDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NvdecDecoder")
            .field("engine", &self.engine.describe())
            .finish()
    }
}

impl NvdecDecoder {
    #[must_use]
    pub fn new(engine: Arc<dyn NvdecEngine>) -> Self {
        Self { engine }
    }

    /// The probed device/session description, for the startup log line.
    #[must_use]
    pub fn describe(&self) -> String {
        self.engine.describe()
    }
}

#[async_trait]
impl KeyframeDecoder for NvdecDecoder {
    async fn decode(&self, keyframe: &[u8]) -> Result<DynamicImage, CvError> {
        // Same discipline as the CPU backend: the session work is
        // synchronous and must stay off the async workers. Failures surface
        // as `CvError::NalDecode` from the engine, identically to the CPU
        // backend, so decode-failure degradation stays backend-agnostic.
        let engine = self.engine.clone();
        let packet = keyframe.to_vec();
        tokio::task::spawn_blocking(move || engine.decode_keyframe(&packet))
            .await
            .map_err(|e| CvError::Scheduler(format!("nvdec decode task panicked: {e}")))?
    }

    /// NVDEC decodes both H.264 and H.265 (the pinned codec-coverage table
    /// in cv/pipeline.md). This is a **statement of intent on the engine
    /// seam** (D7), not a verified capability: an `NvdecDecoder` exists
    /// only downstream of a successful probe, and no probe has ever
    /// succeeded, so nothing here has run against hardware. Declaring HEVC
    /// is what the GPU HEVC-analysis path will hang off once a session
    /// engine lands (V4/D8); whether that needs a scheduler change is
    /// unproven and must be re-checked against the real engine rather than
    /// assumed from this line.
    fn supports(&self, codec: KeyframeCodec) -> bool {
        match codec {
            KeyframeCodec::H264 | KeyframeCodec::H265 => true,
        }
    }

    fn name(&self) -> &'static str {
        "nvdec"
    }
}
