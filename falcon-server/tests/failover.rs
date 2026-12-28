//! Several servers on one database, through the `falcon` binary (adr/0075):
//! two on PostgreSQL share the cameras, answer for each other, and one
//! takes over when the other is killed; a second on SQLite is refused.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use falcon_core::{CameraId, FalconConfig, KeyVaultConfig};
use testkit::{
    ConfigBuilder, HeldPort, MockIssuer, ServerProcess, synthetic_camera_config, write_import,
};

const WAIT: Duration = Duration::from_secs(60);

/// Poll `done` until it holds; returns how long that took.
async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) -> Duration {
    let start = Instant::now();
    while !done().await {
        assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    start.elapsed()
}

/// Where a test's servers keep their configuration, footage and logs. The
/// logs would go with it, so a test that fails prints them first.
struct Workdir(tempfile::TempDir);

impl Workdir {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for Workdir {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let files = std::fs::read_dir(self.path()).into_iter().flatten();
        let mut logs: Vec<_> = files
            .filter_map(|file| Some(file.ok()?.path()))
            .filter(|path| path.extension().is_some_and(|e| e == "log"))
            .collect();
        logs.sort();
        for path in logs {
            // Not UTF-8 where a killed server was cut off, and no second
            // panic whatever happens: that would abort before it is printed.
            let log = std::fs::read(&path).unwrap_or_else(|e| e.to_string().into_bytes());
            let log = String::from_utf8_lossy(&log);
            eprintln!("---- {} ----\n{log}", path.display());
        }
    }
}

/// The binary on `config`, without what nextest tells the tests: it refuses
/// a `FALCON_` variable it does not know.
fn falcon(config: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_falcon"));
    command.arg("--config").arg(config);
    command.env_remove("FALCON_TEST_POSTGRES_SOCKET_DIR");
    command
}

/// A server on `config`, its log beside it.
fn start(config: &Path) -> ServerProcess {
    ServerProcess::spawn(falcon(config).arg("serve"), config.with_extension("log"))
}

/// Ask a server to stop, as an orchestrator does.
fn terminate(server: &ServerProcess) {
    let pid = server.child.id().to_string();
    let asked = Command::new("kill").args(["-TERM", &pid]).status();
    assert!(asked.unwrap().success());
}

fn import(config: &Path, cameras: &[CameraId]) {
    let cameras: Vec<_> = cameras
        .iter()
        .map(|id| {
            let mut camera = synthetic_camera_config(*id);
            camera.url = "synthetic://test/stream?fps=20&keyframe_every=5"
                .parse()
                .unwrap();
            camera.segment_duration_seconds = 1.0;
            camera.detection_enabled = false;
            camera
        })
        .collect();
    let file = write_import(config.with_extension("cameras.toml"), &cameras, None);
    let done = falcon(config)
        .args(["config", "import"])
        .arg(file)
        .output()
        .unwrap();
    assert!(done.status.success(), "{done:?}");
}

/// A server's configuration, with footage in `dir`/segments and a spool of
/// its own.
fn configure(dir: &Path, name: &str, database: &str, issuer: &MockIssuer) -> FalconConfig {
    let key = dir.join("master.key");
    std::fs::write(&key, [42; 32]).unwrap();
    let mut config = ConfigBuilder::in_memory()
        .with_auth(issuer.issuer_url().parse().unwrap(), "falcon")
        .storage_filesystem(dir.join("segments"))
        .database_url(database)
        .build();
    config.storage.spool_dir = dir.join(format!("spool-{name}"));
    config.storage.chunk_duration = Duration::from_secs(2);
    config.storage.encryption.enabled = true;
    config.storage.encryption.key_vault = KeyVaultConfig::File { path: key };
    config
}

fn write(dir: &Path, name: &str, config: &FalconConfig) -> PathBuf {
    let path = dir.join(format!("{name}.toml"));
    std::fs::write(&path, toml::to_string(config).unwrap()).unwrap();
    path
}

/// Issue #46: SQLite serves one server. The second is told why, and the
/// first is unharmed; the file is free again once the first is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_server_on_sqlite_is_refused() {
    let issuer = MockIssuer::start().await;
    let dir = Workdir::new();
    let database = format!(
        "sqlite://{}?mode=rwc",
        dir.path().join("falcon.sqlite").display()
    );
    let first = configure(dir.path(), "first", &database, &issuer);
    let second = configure(dir.path(), "second", &database, &issuer);
    let (first, second) = (
        write(dir.path(), "first", &first),
        write(dir.path(), "second", &second),
    );
    let serve = |config: &Path| {
        let done = falcon(config)
            .arg("serve")
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(!done.status.success(), "{done:?}");
        String::from_utf8_lossy(&done.stderr).into_owned()
    };

    let mut running = start(&first);
    let livez = format!("http://{}/livez", running.listening().await);
    let alive = async || reqwest::get(&livez).await.is_ok_and(|r| r.status() == 200);
    assert!(alive().await);
    let refused = serve(&second);
    assert!(refused.contains("another falcon serves"), "{refused}");
    assert!(alive().await);
    drop(running);

    // A configuration that says so is refused before anything is touched.
    let mut two = configure(dir.path(), "two", &database, &issuer);
    two.cluster.replicas = 2;
    let refused = serve(&write(dir.path(), "two", &two));
    assert!(refused.contains("cluster.replicas is 2"), "{refused}");
}

mod postgres {
    use std::collections::{BTreeMap, BTreeSet};

    use falcon_core::{DatabaseConfig, ReplicaId};
    use falcon_db::{Pool, Recording, RecordingStatus, Repositories, Segment, SegmentWindow};
    use jiff::{SignedDuration, Timestamp};
    use testkit::PostgresDatabase;

    use super::*;

    const LEASE: Duration = Duration::from_secs(3);

    /// The cluster as its database has it.
    struct Observer {
        repos: Repositories,
        since: Timestamp,
    }

    impl Observer {
        async fn new(url: String) -> Self {
            let config = DatabaseConfig {
                url,
                max_connections: 2,
                ..DatabaseConfig::default()
            };
            Self {
                repos: Repositories::from_pool(Pool::connect(&config).await.unwrap()),
                since: Timestamp::now(),
            }
        }

        /// The cameras each server records, by the address it is reached at.
        async fn shares(&self) -> BTreeMap<String, BTreeSet<CameraId>> {
            let view = self.repos.camera_leases.view(ReplicaId::new()).await;
            let mut shares = BTreeMap::<_, BTreeSet<_>>::new();
            for (camera, address) in view.unwrap().elsewhere {
                shares.entry(address.unwrap()).or_default().insert(camera);
            }
            shares
        }

        async fn sizes(&self) -> Vec<usize> {
            self.shares().await.values().map(BTreeSet::len).collect()
        }

        /// The camera's footage, as every timeline and playlist lists it.
        async fn footage(&self, camera: CameraId) -> Vec<Segment> {
            let window = SegmentWindow {
                from: self.since,
                to: Timestamp::now() + SignedDuration::from_hours(1),
            };
            let segments = &self.repos.segments;
            segments
                .list_for_camera_in_window(camera, window, 10_000, 0)
                .await
                .unwrap()
        }

        async fn recordings(&self, camera: CameraId) -> Vec<Recording> {
            let all = self.repos.recordings.list_for_camera(camera, 100, 0).await;
            all.unwrap()
        }

        /// How many of the camera's recordings begun before `died` are
        /// still active.
        async fn recordings_left_active(&self, camera: CameraId, died: Timestamp) -> usize {
            let all = self.recordings(camera).await;
            let active = |r: &&Recording| r.status == RecordingStatus::Active;
            all.iter()
                .filter(active)
                .filter(|r| r.started_at < died)
                .count()
        }

        /// The camera's last recording begun before `died` failed at the end
        /// of its last segment, and the camera is being recorded now.
        async fn assert_cut_short(&self, camera: CameraId, died: Timestamp) {
            let all = self.recordings(camera).await;
            assert_eq!(all[0].status, RecordingStatus::Active, "{all:?}");
            let cut = all.iter().find(|r| r.started_at < died).unwrap();
            assert_eq!(cut.status, RecordingStatus::Failed);
            let segments = self.repos.segments.list_for_recording(cut.id, 10_000, 0);
            let segments = segments.await.unwrap();
            let last = segments.last().unwrap();
            let length = SignedDuration::try_from_secs_f64(last.duration_seconds).unwrap();
            assert_eq!(cut.ended_at, Some(last.started_at + length));
        }

        async fn records_past(&self, cameras: &[CameraId], from: Timestamp) {
            until("every camera to be recorded", async || {
                for camera in cameras {
                    let footage = self.footage(*camera).await;
                    if footage.iter().filter(|s| s.started_at > from).count() < 2 {
                        return false;
                    }
                }
                true
            })
            .await;
        }
    }

    /// Seconds from the end of each segment to the start of the next:
    /// negative where two overlap.
    fn gaps(footage: &[Segment]) -> Vec<f64> {
        let pairs = footage.iter().zip(footage.iter().skip(1));
        pairs
            .map(|(a, b)| {
                let apart = b.started_at.duration_since(a.started_at);
                apart.as_secs_f64() - a.duration_seconds
            })
            .collect()
    }

    fn widest(footage: &[Segment]) -> f64 {
        gaps(footage).into_iter().fold(0.0, f64::max)
    }

    /// No two servers ever recorded the camera at once.
    fn assert_no_overlap(camera: CameraId, footage: &[Segment]) {
        for (gap, pair) in gaps(footage).iter().zip(footage.windows(2)) {
            let [a, b] = pair else { unreachable!() };
            assert!(
                a.recording_id == b.recording_id || *gap > -0.25,
                "{camera}: recordings overlap by {gap}s"
            );
        }
    }

    /// The configurations of two servers sharing `database`, `lease` long
    /// leases and `chunk` long chunks, each with the address it is reached at.
    /// They tell each other that address before they listen, and one that
    /// comes back has the same, so each has a port held for it.
    fn pair(
        dir: &Path,
        database: &PostgresDatabase,
        issuer: &MockIssuer,
        (lease, chunk): (Duration, Duration),
    ) -> [(PathBuf, String, HeldPort); 2] {
        ["first", "second"].map(|name| {
            let port = HeldPort::new();
            let mut config = configure(dir, name, &database.url(), issuer);
            config.server.bind = port.address().to_string();
            config.cluster.replicas = 2;
            config.cluster.lease_ttl = lease;
            config.cluster.advertise_host = Some("127.0.0.1".into());
            config.storage.chunk_duration = chunk;
            // The load balancer's, whichever server answers.
            config.server.public_origin = Some("http://falcon.test".parse().unwrap());
            let address = config.peer_origin().unwrap().to_string();
            (write(dir, name, &config), address, port)
        })
    }

    struct Client {
        http: reqwest::Client,
        base: String,
        bearer: String,
    }

    impl Client {
        fn new(address: &str, issuer: &MockIssuer) -> Self {
            Self {
                http: reqwest::Client::new(),
                base: address.trim_end_matches('/').to_owned(),
                bearer: testkit::signed_token(&issuer.issuer_url(), "falcon", "e2e", &["admin"]),
            }
        }

        /// The state and failure of an export job, once it has finished.
        async fn export(&self, camera: CameraId, from: Timestamp, to: Timestamp) -> String {
            let submitted = self
                .http
                .post(format!("{}/api/cameras/{camera}/exports", self.base))
                .bearer_auth(&self.bearer)
                .json(&serde_json::json!({ "from": from, "to": to }))
                .send()
                .await
                .unwrap();
            assert_eq!(submitted.status(), 202);
            let mut job: serde_json::Value = submitted.json().await.unwrap();
            let path = format!("/api/exports/{}", job["id"].as_str().unwrap());
            until("the export to finish", async || {
                job = self.get(&path).await.json().await.unwrap();
                !job["finished_at"].is_null()
            })
            .await;
            job.to_string()
        }

        async fn get(&self, path: &str) -> reqwest::Response {
            let request = self.http.get(format!("{}{path}", self.base));
            request.bearer_auth(&self.bearer).send().await.unwrap()
        }

        /// The path and query of the URL the API hands a player in `field`.
        async fn media(&self, path: &str, field: &str) -> String {
            let answer = self.get(path).await;
            assert_eq!(answer.status(), 200, "{path}");
            let answer: serde_json::Value = answer.json().await.unwrap();
            let url: url::Url = answer[field].as_str().unwrap().parse().unwrap();
            format!("{}?{}", url.path(), url.query().unwrap())
        }

        /// Play a playlist and every URI in it.
        async fn plays(&self, playlist: &str) -> bool {
            let answer = self.get(playlist).await;
            if answer.status() != 200 {
                return false;
            }
            let text = answer.text().await.unwrap();
            let (folder, _) = playlist.split_once('?').unwrap();
            let folder = folder.rsplit_once('/').unwrap().0;
            let mut played = 0;
            for uri in text.lines().filter(|line| !line.starts_with('#')) {
                if self.get(&format!("{folder}/{uri}")).await.status() != 200 {
                    return false;
                }
                played += 1;
            }
            played > 0
        }
    }

    /// Issue #46, the chaos test: of two servers one is killed with
    /// SIGKILL. The other has every camera within the lease, no footage
    /// overlaps, and what is missing is bounded by the lease and the chunk
    /// the dead one was writing, which comes back with it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_killed_server_is_taken_over_within_the_lease() {
        let issuer = MockIssuer::start().await;
        let dir = Workdir::new();
        let database = PostgresDatabase::create().await;
        let times = (LEASE, Duration::from_secs(2));
        let [first, second] = pair(dir.path(), &database, &issuer, times);
        let cameras: Vec<CameraId> = (0..4).map(|_| CameraId::new()).collect();
        import(&first.0, &cameras);
        let cluster = Observer::new(database.url()).await;

        let doomed = start(&first.0);
        until("the first server to record them all", async || {
            cluster.sizes().await == [4]
        })
        .await;
        let _survivor = start(&second.0);
        until("an even share each", async || {
            cluster.sizes().await == [2, 2]
        })
        .await;
        cluster.records_past(&cameras, Timestamp::now()).await;

        // Either answers for a camera the other records.
        let shares = cluster.shares().await;
        let theirs = *shares[&first.1].first().unwrap();
        let at_second = Client::new(&second.1, &issuer);
        let live = at_second
            .media(&format!("/api/cameras/{theirs}/live"), "playlist_url")
            .await;
        until("live view through the other server", async || {
            at_second.get(&live).await.status() == 200
        })
        .await;
        let mut events = at_second.get("/api/events/stream").await;
        let told = async {
            let mut heard = String::new();
            loop {
                let more = events.chunk().await.unwrap().expect("the stream goes on");
                heard.push_str(&String::from_utf8_lossy(&more));
                let mut lines = heard.lines();
                if lines.any(|l| l.contains("segment") && l.contains(&theirs.to_string())) {
                    break;
                }
            }
        };
        let told = tokio::time::timeout(WAIT, told).await;
        assert!(told.is_ok(), "the other server's events are not streamed");
        drop(events);

        // SIGKILL.
        let killed_at = Timestamp::now();
        drop(doomed);
        let taken = until("the survivor to have every camera", async || {
            cluster.shares().await.get(&second.1).map(BTreeSet::len) == Some(4)
        })
        .await;
        assert!(
            taken < LEASE + Duration::from_secs(1),
            "taken over after {taken:?}, with leases of {LEASE:?}"
        );
        cluster.records_past(&cameras, killed_at).await;
        // The lease, the chunk being written with the segment after it, and
        // time for a busy machine to start four cameras.
        let bound = LEASE.as_secs_f64() + 2.0 + 2.0 + 3.0;
        let mut missing = BTreeMap::new();
        for camera in &cameras {
            let footage = cluster.footage(*camera).await;
            assert!(widest(&footage) < bound, "{camera}: {:?}", gaps(&footage));
            missing.insert(*camera, widest(&footage));
        }
        // What is listed plays, whoever recorded it.
        let to = Timestamp::now();
        let window = format!("from={:.3}&to={to:.3}", cluster.since);
        let vod = at_second
            .media(
                &format!("/api/cameras/{theirs}/timeline?{window}"),
                "vod_playlist_url",
            )
            .await;
        until("the footage of both servers to play", async || {
            at_second.plays(&vod).await
        })
        .await;

        // It comes back, with the footage it had not stored, and gets its
        // share again.
        let _back = start(&first.0);
        until("an even share each again", async || {
            cluster.sizes().await == [2, 2]
        })
        .await;
        cluster.records_past(&cameras, Timestamp::now()).await;
        until("the dead server's last chunks to be sealed", async || {
            let open = cluster.repos.chunks.list_open(1_000).await.unwrap();
            !open.iter().any(|open| open.chunk.started_at < killed_at)
        })
        .await;
        for camera in &shares[&first.1] {
            let footage = cluster.footage(*camera).await;
            assert!(widest(&footage) <= missing[camera], "{camera}");
            // Issue #152: what the dead server was recording ends where its
            // footage does, and what the live ones record goes on.
            until("the dead server's recordings to end", async || {
                cluster.recordings_left_active(*camera, killed_at).await == 0
            })
            .await;
            cluster.assert_cut_short(*camera, killed_at).await;
        }

        println!("taken over after {taken:?}; missing at worst, in seconds: {missing:?}");
        for camera in &cameras {
            assert_no_overlap(*camera, &cluster.footage(*camera).await);
        }
    }

    /// Issue #46: while two servers run, a clip asked of the one that does
    /// not record the camera holds the footage only the other can read, and
    /// an export says it cannot. One that is asked to stop stores all it
    /// recorded and hands its camera over at once, not when its lease ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stopped_server_hands_its_camera_over_at_once() {
        const LONG_LEASE: Duration = Duration::from_secs(30);
        // Longer than the test: what is recorded stays in the spool.
        const LONG_CHUNK: Duration = Duration::from_secs(300);

        let issuer = MockIssuer::start().await;
        let dir = Workdir::new();
        let database = PostgresDatabase::create().await;
        let times = (LONG_LEASE, LONG_CHUNK);
        let [first, second] = pair(dir.path(), &database, &issuer, times);
        let cameras = [CameraId::new(), CameraId::new()];
        import(&first.0, &cameras);
        let cluster = Observer::new(database.url()).await;
        let mut stopping = start(&first.0);
        until("the first server to record both", async || {
            cluster.sizes().await == [2]
        })
        .await;
        let _peer = start(&second.0);
        until("one camera each", async || cluster.sizes().await == [1, 1]).await;
        cluster.records_past(&cameras, Timestamp::now()).await;

        let theirs = *cluster.shares().await[&first.1].first().unwrap();
        let to = cluster.footage(theirs).await.last().unwrap().started_at;
        let clip = format!("/api/cameras/{theirs}/clip?from={}&to={to}", cluster.since);
        let [recorder, other] = [&first, &second].map(|(_, at, _)| Client::new(at, &issuer));
        let (whole, passed_on) = (recorder.get(&clip).await, other.get(&clip).await);
        assert_eq!(whole.status(), 200);
        assert_eq!(passed_on.status(), 200);
        let whole = whole.bytes().await.unwrap();
        assert!(!whole.is_empty());
        assert_eq!(whole, passed_on.bytes().await.unwrap());
        let ready = recorder.export(theirs, cluster.since, to).await;
        assert!(ready.contains(r#""ready""#), "{ready}");
        let refused = other.export(theirs, cluster.since, to).await;
        assert!(refused.contains("still being recorded"), "{refused}");

        let stopped_at = Timestamp::now();
        terminate(&stopping);
        let taken = until("the other server to have both", async || {
            cluster.shares().await.get(&second.1).map(BTreeSet::len) == Some(2)
        })
        .await;
        // At its last beat before stopping the lease had 20 s or more left.
        assert!(
            taken < LONG_LEASE / 2,
            "taken over after {taken:?}, with leases of {LONG_LEASE:?}"
        );
        cluster.records_past(&cameras, stopped_at).await;
        assert!(stopping.child.wait().unwrap().success());
        let open = cluster.repos.chunks.list_open(1_000).await.unwrap();
        let left = open
            .iter()
            .find(|open| open.chunk.camera_id == theirs && open.chunk.started_at < stopped_at);
        assert!(left.is_none(), "not stored: {left:?}");
        let footage = cluster.footage(theirs).await;
        assert_no_overlap(theirs, &footage);
        // Nothing is missing but the handover.
        let bound = taken.as_secs_f64() + 5.0;
        assert!(widest(&footage) < bound, "{:?}", gaps(&footage));
    }

    /// The setup token the server on `config` logged.
    async fn setup_token(config: &Path) -> String {
        let mut token = None;
        until("a setup token in the log", async || {
            let log = std::fs::read_to_string(config.with_extension("log")).unwrap_or_default();
            // 32 bytes in hex, and nothing else in the log is so long.
            token = log
                .lines()
                .filter(|line| line.contains("setup_token"))
                .flat_map(|line| line.split(|c: char| !c.is_ascii_hexdigit()))
                .find(|word| word.len() == 64)
                .map(str::to_owned);
            token.is_some()
        })
        .await;
        token.unwrap()
    }

    /// Issue #135: two servers give the same answer about first-run setup,
    /// each camera's measurements and an export job, whichever is asked, and
    /// say so in time when the one that knew is killed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn either_server_answers_for_measurements_exports_and_setup() {
        let issuer = MockIssuer::start().await;
        let dir = Workdir::new();
        let database = PostgresDatabase::create().await;
        // Long enough to look at a server that is gone and still has its
        // lease.
        let lease = Duration::from_secs(10);
        let [first, second] = pair(
            dir.path(),
            &database,
            &issuer,
            (lease, Duration::from_secs(2)),
        );
        let cameras = [CameraId::new(), CameraId::new()];
        import(&first.0, &cameras);
        let cluster = Observer::new(database.url()).await;
        let doomed = start(&first.0);
        let _survivor = start(&second.0);
        until("one camera each", async || cluster.sizes().await == [1, 1]).await;
        let [a, b] = [&first, &second].map(|(_, at, _)| Client::new(at, &issuer));
        for server in [&a, &b] {
            until("the server to serve", async || {
                let setup = format!("{}/api/setup", server.base);
                reqwest::get(&setup).await.is_ok_and(|r| r.status() == 200)
            })
            .await;
        }

        // Setup, before anybody signs in: the token of one, at the other.
        let tokens = [setup_token(&first.0).await, setup_token(&second.0).await];
        assert_ne!(tokens[0], tokens[1]);
        let setup = async |at: &Client, token: &str| {
            let asked = at.http.post(format!("{}/api/setup", at.base));
            let admin = serde_json::json!({
                "setup_token": token, "username": "root", "password": "correct horse",
            });
            asked.json(&admin).send().await.unwrap().status().as_u16()
        };
        let required = async |at: &Client| {
            let answer: serde_json::Value = at.get("/api/setup").await.json().await.unwrap();
            answer["required"].as_bool().unwrap()
        };
        assert!(required(&a).await && required(&b).await);
        assert_eq!(setup(&b, "guess").await, 401);
        assert_eq!(setup(&b, &tokens[0]).await, 201);
        for server in [&a, &b] {
            assert!(!required(server).await);
            for token in &tokens {
                assert_eq!(setup(server, token).await, 409, "it works once");
            }
        }

        // Measurements.
        let measured = async |at: &Client| {
            let answer = at.get("/api/system/camera-health").await;
            assert_eq!(answer.status(), 200);
            let entries: Vec<serde_json::Value> = answer.json().await.unwrap();
            let since = |entry: &serde_json::Value| {
                let id: CameraId = entry["camera_id"].as_str().unwrap().parse().unwrap();
                (id, entry["measured_since"].as_str().map(str::to_owned))
            };
            entries.iter().map(since).collect::<BTreeMap<_, _>>()
        };
        until("both to report every camera alike", async || {
            let (at_a, at_b) = (measured(&a).await, measured(&b).await);
            at_a.len() == 2 && at_a.values().all(Option::is_some) && at_a == at_b
        })
        .await;

        // An export job, submitted to one and asked after at the other.
        cluster.records_past(&cameras, Timestamp::now()).await;
        let theirs = *cluster.shares().await[&first.1].first().unwrap();
        let to = cluster.footage(theirs).await.last().unwrap().started_at;
        let ready = a.export(theirs, cluster.since, to).await;
        let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
        assert_eq!(ready["status"], "ready", "{ready}");
        let job = format!("/api/exports/{}", ready["id"].as_str().unwrap());
        let read = async |at: &Client, path: &str| -> serde_json::Value {
            let answer = at.get(path).await;
            assert_eq!(answer.status(), 200, "{path}");
            answer.json().await.unwrap()
        };
        assert_eq!(read(&b, &job).await, read(&a, &job).await);
        assert_eq!(
            read(&b, "/api/exports").await,
            read(&a, "/api/exports").await
        );
        let file = format!("{job}/download");
        let (here, there) = (a.get(&file).await, b.get(&file).await);
        assert_eq!(
            (here.status(), there.status()),
            (reqwest::StatusCode::OK, reqwest::StatusCode::OK)
        );
        let here = here.bytes().await.unwrap();
        assert_eq!(here.len() as u64, ready["size_bytes"].as_u64().unwrap());
        assert_eq!(here, there.bytes().await.unwrap());
        // Signed by the one that made it, with the key either gives.
        let manifest = format!("{job}/manifest");
        let signed = read(&b, &manifest).await;
        assert_eq!(signed, read(&a, &manifest).await);
        let key = read(&b, "/api/export-signing-key").await;
        assert_eq!(key, read(&a, "/api/export-signing-key").await);
        let signed: falcon_core::SignedManifest = serde_json::from_value(signed).unwrap();
        let key = key["public_key"].as_str().unwrap();
        falcon_live::manifest::verify(&here[..], &signed, key).unwrap();
        let anonymous = b
            .http
            .get(format!("{}{file}", b.base))
            .send()
            .await
            .unwrap();
        assert_eq!(anonymous.status(), 401);

        // The others take its server for gone while it runs on, as when the
        // database was out of its reach for longer than its lease: the job
        // has failed, there too, though the file is still in its memory.
        let id = ready["id"].as_str().unwrap().parse().unwrap();
        let holder = cluster.repos.export_jobs.holder(id).await.unwrap();
        let holder = holder.unwrap().replica;
        until("the job to be settled as lost", async || {
            // Again if it renewed its lease before anybody looked.
            cluster.repos.camera_leases.leave(holder).await.unwrap();
            read(&b, &job).await["status"] == "failed"
        })
        .await;
        assert_eq!(read(&a, &job).await, read(&b, &job).await);
        for server in [&a, &b] {
            let answer = server.get(&file).await;
            assert_eq!(answer.status(), 409, "{}", server.base);
            assert!(answer.text().await.unwrap().contains("is gone"));
        }
        until("one camera each again", async || {
            cluster.sizes().await == [1, 1]
        })
        .await;

        // Another export, of whichever camera it records now.
        cluster.records_past(&cameras, Timestamp::now()).await;
        let theirs = *cluster.shares().await[&first.1].first().unwrap();
        let ours = *cluster.shares().await[&second.1].first().unwrap();
        let to = cluster.footage(theirs).await.last().unwrap().started_at;
        let from = to - jiff::SignedDuration::from_secs(2);
        let ready = a.export(theirs, from, to).await;
        let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
        assert_eq!(ready["status"], "ready", "{ready}");
        let job = format!("/api/exports/{}", ready["id"].as_str().unwrap());
        let file = format!("{job}/download");
        assert_eq!(b.get(&file).await.status(), 200);

        // SIGKILL. While its lease lasts it is asked in vain, and not for
        // long; its measurements are gone, not frozen.
        drop(doomed);
        let asked = Instant::now();
        assert_eq!(b.get(&file).await.status(), 503);
        let left = measured(&b).await;
        assert!(left[&ours].is_some());
        assert!(left[&theirs].is_none(), "{left:?}");
        assert!(asked.elapsed() < Duration::from_secs(8), "{asked:?}");
        // Then the job has failed, for good and with a reason.
        until("the job to have failed", async || {
            read(&b, &job).await["status"] == "failed"
        })
        .await;
        let lost = read(&b, &job).await;
        assert!(
            lost["error"].as_str().unwrap().contains("is gone"),
            "{lost}"
        );
        assert!(lost["download_url"].is_null() && !lost["expires_at"].is_null());
        assert_eq!(b.get(&file).await.status(), 409);
        until("the survivor to measure both", async || {
            measured(&b).await.values().all(Option::is_some)
        })
        .await;
    }
}
