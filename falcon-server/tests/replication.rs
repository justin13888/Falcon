//! Replication end to end through the `falcon` binary (adr/0063): a server
//! records a camera to its disk and a replica, dies without warning and
//! loses its disk and database, and is rebuilt from the replica with
//! `falcon backup restore`, checked with `falcon backup verify`, and
//! carries on. What it recorded after its last database snapshot is back
//! too, and plays (adr/0087).

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use falcon_core::{KeyVaultConfig, StorageBackendConfig};
use testkit::{ConfigBuilder, MockIssuer};

const EXE: &str = env!("CARGO_BIN_EXE_falcon");
const WAIT: Duration = Duration::from_secs(60);

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A server that is killed when the test ends, however it ends.
struct Server {
    child: Child,
    base: String,
    ops: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        // SIGKILL: what a fire or a thief leaves time for.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Site {
    dir: tempfile::TempDir,
    config: PathBuf,
    base: String,
    ops: String,
}

impl Site {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn falcon(&self, args: &[&str]) -> Output {
        Command::new(EXE)
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .output()
            .unwrap()
    }

    async fn serve(&self) -> Server {
        let child = Command::new(EXE)
            .arg("--config")
            .arg(&self.config)
            .arg("serve")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Server {
            child,
            base: self.base.clone(),
            ops: self.ops.clone(),
        };
        let url = format!("{}/livez", server.base);
        until("the server to serve", async || {
            if let Some(status) = server.child.try_wait().unwrap() {
                panic!("the server exited: {status}");
            }
            reqwest::get(&url).await.is_ok_and(|r| r.status() == 200)
        })
        .await;
        server
    }
}

/// Poll `done` until it holds.
async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Files under `dir` whose name ends in `suffix`.
fn files(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path, suffix));
        } else if path.to_string_lossy().ends_with(suffix) {
            found.push(path);
        }
    }
    found.sort();
    found
}

async fn site(issuer: &MockIssuer) -> Site {
    let dir = tempfile::tempdir().unwrap();
    let server = dir.path().join("server");
    std::fs::create_dir(&server).unwrap();
    let key = dir.path().join("master.key");
    std::fs::write(&key, [42; 32]).unwrap();
    let bind = format!("127.0.0.1:{}", free_port());
    let ops = format!("127.0.0.1:{}", free_port());
    let mut config = ConfigBuilder::in_memory()
        .with_auth(url::Url::parse(&issuer.issuer_url()).unwrap(), "falcon")
        .bind(&bind)
        .ops_bind(&ops)
        .public_origin(url::Url::parse(&format!("http://{bind}")).unwrap())
        .storage_filesystem(server.join("segments"))
        .database_url(format!(
            "sqlite://{}?mode=rwc",
            server.join("falcon.sqlite").display()
        ))
        .build();
    config.storage.chunk_duration = Duration::from_secs(2);
    config.storage.encryption.enabled = true;
    config.storage.encryption.key_vault = KeyVaultConfig::File { path: key };
    config.storage.replicas = vec![StorageBackendConfig::Filesystem {
        root: dir.path().join("replica"),
    }];
    let path = dir.path().join("falcon.toml");
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    Site {
        dir,
        config: path,
        base: format!("http://{bind}"),
        ops: format!("http://{ops}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_lost_with_its_disk_comes_back_from_its_replica() {
    let issuer = MockIssuer::start().await;
    let site = site(&issuer).await;
    let cameras = site.path("cameras.toml");
    std::fs::write(
        &cameras,
        r#"
            [cameras.front]
            id = "0192f7b8-7c80-7000-8000-0000000000f1"
            name = "Front"
            url = "synthetic://front/stream?fps=30&keyframe_every=5"
        "#,
    )
    .unwrap();
    let imported = site.falcon(&["config", "import", cameras.to_str().unwrap()]);
    assert!(imported.status.success(), "{imported:?}");
    let replica = site.path("replica");

    // Record. Chunks reach the replica as they are finished.
    let server = site.serve().await;
    until("two chunks in the replica", async || {
        files(&replica.join("cameras"), ".chunk").len() >= 2
    })
    .await;
    let metrics = reqwest::get(format!("{}/metrics", server.ops))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for gauge in [
        "falcon_replication_lag_seconds",
        "falcon_replication_pending",
    ] {
        assert!(metrics.contains(gauge), "{gauge} is not published");
    }
    drop(server);

    // The next boot finds the first snapshot older than the footage. Age it
    // out, so this one takes another that lists the chunks above.
    for root in ["server/segments/database", "replica/database"] {
        let _ = std::fs::remove_dir_all(site.path(root));
    }
    let server = site.serve().await;
    until("a snapshot in the replica", async || {
        !files(&replica.join("database"), "manifest").is_empty()
    })
    .await;
    // Everything recorded from here on is footage the snapshot cannot list.
    let after_snapshot = jiff::Timestamp::now();
    let at_snapshot = files(&replica.join("cameras"), ".chunk");
    until("later chunks in the replica", async || {
        files(&replica.join("cameras"), ".chunk").len() >= at_snapshot.len() + 3
    })
    .await;
    drop(server);
    let lost_at = jiff::Timestamp::now();
    let replicated = files(&replica.join("cameras"), ".chunk");

    // The site burns down: the disk and the database go with it.
    let lost = site.path("server");
    let recorded = files(&lost.join("segments/cameras"), ".chunk");
    assert!(recorded.len() >= 2);
    std::fs::rename(&lost, site.path("ashes")).unwrap();

    let restored = site.falcon(&["backup", "restore"]);
    let text = String::from_utf8_lossy(&restored.stdout).into_owned();
    assert!(restored.status.success(), "{restored:?}");
    assert!(text.contains("restored"), "{text}");
    assert!(text.contains("added"), "{text}");
    let chunks = files(&lost.join("segments/cameras"), ".chunk");
    let names = |chunks: &[PathBuf], root: &Path| -> Vec<PathBuf> {
        let name = |chunk: &PathBuf| chunk.strip_prefix(root).unwrap().to_path_buf();
        chunks.iter().map(name).collect()
    };
    assert_eq!(
        names(&chunks, &lost.join("segments")),
        names(&replicated, &replica),
        "every chunk the replica holds is back"
    );
    for chunk in &chunks {
        let before = site.path("ashes").join(chunk.strip_prefix(&lost).unwrap());
        assert_eq!(
            std::fs::read(chunk).unwrap(),
            std::fs::read(before).unwrap()
        );
    }

    // A second run finds nothing to do.
    let again = site.falcon(&["backup", "restore", "--footage-only"]);
    let text = String::from_utf8_lossy(&again.stdout).into_owned();
    assert!(again.status.success(), "{again:?}");
    assert!(text.contains("copied 0 object(s)"), "{text}");
    assert!(!text.contains("added"), "{text}");

    // Every fragment reads back from the replica.
    let verified = site.falcon(&["backup", "verify", "--read"]);
    let text = String::from_utf8_lossy(&verified.stdout).into_owned();
    assert!(verified.status.success(), "{text}\n{verified:?}");
    assert!(text.contains("complete"), "{text}");

    // And the rebuilt server goes on: it lists the recording from before, and
    // what the camera records now is replicated.
    let server = site.serve().await;
    let token = testkit::signed_token(&issuer.issuer_url(), "falcon", "e2e", &["admin"]);
    let api = falcon_client::Client::new(&server.base)
        .unwrap()
        .with_bearer_auth(falcon_client::SecretString::from(token.clone()));
    let camera = api.list_cameras(None).await.unwrap().into_inner();
    let camera = camera.first().expect("the camera is back").id;
    let recordings = api
        .list_recordings(
            camera,
            Some(falcon_client::ListRecordingsParams::default().limit(50)),
        )
        .await
        .unwrap()
        .into_inner();
    let old = chunks
        .first()
        .unwrap()
        .to_string_lossy()
        .split("recording-")
        .nth(1)
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_string();
    assert!(
        recordings.iter().any(|r| r.id.to_string() == old),
        "recording {old} is listed"
    );
    // The footage from after the snapshot plays. What the server records now
    // is later than that.
    let clip = format!(
        "{}/api/cameras/{camera}/clip?from={after_snapshot}&to={lost_at}",
        server.base
    );
    let clip = reqwest::Client::new()
        .get(clip)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(clip.status(), 200);
    assert!(!clip.bytes().await.unwrap().is_empty());
    until("new footage in the replica", async || {
        files(&replica.join("cameras"), ".chunk").len() > replicated.len()
    })
    .await;
}
