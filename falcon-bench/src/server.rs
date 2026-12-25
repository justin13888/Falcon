//! The `falcon` child process under measurement.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use testkit::ConfigBuilder;

use super::Args;
use super::cv::YOLO_MODEL_ENV;

// ---------------------------------------------------------------------------
// Child-process plumbing
// ---------------------------------------------------------------------------

pub(super) struct Server {
    child: Child,
    base: String,
    ops_base: String,
}

impl Server {
    /// Spawn the falcon binary with `cameras` synthetic cameras, data under
    /// `dir`, and ephemeral main/ops ports. When `detection_model` is `Some`,
    /// the cameras run object detection against that ONNX model (the `cv`
    /// scenario); otherwise CV is off so the recording path is measured alone.
    pub(super) fn spawn(
        args: &Args,
        dir: &Path,
        cameras: u32,
        detection_model: Option<&Path>,
    ) -> Self {
        let cameras = (0..cameras)
            .map(|i| {
                let id = falcon_core::CameraId::new();
                let mut cam = testkit::synthetic_camera_config(id);
                cam.url = url::Url::parse(&format!(
                    "synthetic://bench-{i}/stream?fps={}&keyframe_every={}",
                    args.fps, args.fps
                ))
                .expect("camera url");
                // CV runs only for the `cv` scenario; face recognition stays off.
                cam.detection_enabled = detection_model.is_some();
                cam.face_enabled = false;
                cam
            })
            .collect();
        Self::launch(args, dir, cameras, detection_model, None)
    }

    /// Spawn the falcon binary over `cameras`, optionally under `pinned`, a
    /// wrapper command that execs it in place
    /// ([`cpu_budget::pinned_command`](super::cpu_budget::pinned_command)).
    pub(super) fn launch(
        args: &Args,
        dir: &Path,
        cameras: Vec<falcon_core::CameraConfig>,
        detection_model: Option<&Path>,
        pinned: Option<&[String]>,
    ) -> Self {
        let port = free_port();
        let ops_port = free_port();
        let bind = format!("127.0.0.1:{port}");
        let ops_bind = format!("127.0.0.1:{ops_port}");

        let builder = ConfigBuilder::in_memory()
            .bind(&bind)
            .ops_bind(&ops_bind)
            .enable_ui(false)
            .public_origin(url::Url::parse(&format!("http://{bind}")).expect("origin"))
            .database_url(format!(
                "sqlite://{}?mode=rwc",
                dir.join("falcon.sqlite").display()
            ))
            .storage_filesystem(dir.join("segments"));
        let cfg_path = dir.join("falcon.toml");
        builder.write_toml(&cfg_path);
        // Cameras and the detector live in the database (adr/0046): import
        // them before the server starts, so it boots straight into them.
        let detection = detection_model.map(|model| falcon_core::DetectionConfig {
            enabled: true,
            model_path: model.to_path_buf(),
            ..falcon_core::DetectionConfig::default()
        });
        let import_path =
            testkit::write_import(dir.join("import.toml"), &cameras, detection.as_ref());
        let imported = Command::new(&args.falcon_bin)
            .args([
                "--config",
                cfg_path.to_str().expect("utf8 path"),
                "config",
                "import",
                import_path.to_str().expect("utf8 path"),
            ])
            .env_remove(YOLO_MODEL_ENV)
            .output()
            .unwrap_or_else(|e| panic!("run {} config import: {e}", args.falcon_bin.display()));
        assert!(
            imported.status.success(),
            "config import failed: {}",
            String::from_utf8_lossy(&imported.stderr)
        );

        let mut command = match pinned {
            Some([wrapper, wrapper_args @ ..]) => {
                let mut c = Command::new(wrapper);
                c.args(wrapper_args).arg(&args.falcon_bin);
                c
            }
            _ => Command::new(&args.falcon_bin),
        };
        command
            .args(["--config", cfg_path.to_str().expect("utf8 path"), "serve"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // The gating var is `FALCON_`-prefixed, so figment's env overlay
            // would otherwise reject it as an unknown config key (the config
            // denies unknown fields). Never leak it into the child.
            .env_remove(YOLO_MODEL_ENV);
        let child = command.spawn().unwrap_or_else(|e| {
            panic!(
                "spawn {}: {e}. Build it with: cargo build --release -p falcon-server --features dev-noauth",
                args.falcon_bin.display()
            )
        });
        Self {
            child,
            base: format!("http://{bind}"),
            ops_base: format!("http://{ops_bind}"),
        }
    }

    pub(super) async fn wait_ready(&mut self) -> Duration {
        let started = Instant::now();
        let client = reqwest::Client::new();
        let deadline = started + Duration::from_secs(60);
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "falcon exited during boot ({status}). If it refused to start without auth, \
                     rebuild with --features dev-noauth"
                );
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("falcon never became ready");
            }
            if let Ok(resp) = client.get(format!("{}/readyz", self.ops_base)).send().await
                && resp.status() == reqwest::StatusCode::OK
            {
                return started.elapsed();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(super) async fn scrape_metrics(&self) -> String {
        reqwest::get(format!("{}/metrics", self.ops_base))
            .await
            .expect("metrics scrape")
            .text()
            .await
            .expect("metrics body")
    }

    /// `GET /api{path}`. The bench runs `dev-noauth`, which accepts any
    /// bearer token but still requires one.
    pub(super) async fn api_get(&self, path: &str) -> serde_json::Value {
        let resp = reqwest::Client::new()
            .get(format!("{}/api{path}", self.base))
            .bearer_auth("bench")
            .send()
            .await
            .expect("api request");
        assert!(resp.status().is_success(), "{path}: {}", resp.status());
        resp.json().await.expect("api body")
    }

    /// utime + stime in clock ticks from `/proc/<pid>/stat`.
    pub(super) fn cpu_ticks(&self) -> u64 {
        let stat =
            std::fs::read_to_string(format!("/proc/{}/stat", self.child.id())).unwrap_or_default();
        // utime/stime are fields 14+15 (1-indexed) — fields 12+13 of the
        // remainder after the parenthesized comm field.
        let after = stat.rsplit(") ").next().unwrap_or("");
        let fields: Vec<&str> = after.split_whitespace().collect();
        let utime: u64 = fields.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
        let stime: u64 = fields.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
        utime + stime
    }

    /// Peak RSS in bytes from `/proc/<pid>/status` VmHWM (kernel-tracked
    /// high-water mark — no sampling loop needed).
    pub(super) fn peak_rss_bytes(&self) -> u64 {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id()))
            .unwrap_or_default();
        status
            .lines()
            .find(|l| l.starts_with("VmHWM:"))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<u64>().ok())
            .map_or(0, |kb| kb * 1024)
    }

    /// SIGKILL — no drain, no signal handler, nothing the process can do.
    /// The `crash-recovery` scenario exists to skip the graceful path that
    /// `boot-to-ready` already measures.
    pub(super) fn sigkill(&mut self) {
        let _ = self.child.kill();
    }

    pub(super) fn sigterm(&self) {
        let _ = Command::new("kill")
            .args(["-s", "TERM", &self.child.id().to_string()])
            .status();
    }

    pub(super) fn wait_exit(&mut self) -> Duration {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(40);
        loop {
            if let Ok(Some(_)) = self.child.try_wait() {
                return started.elapsed();
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return started.elapsed();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

pub(super) fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}
