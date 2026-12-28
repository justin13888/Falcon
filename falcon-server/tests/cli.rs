//! The admin CLI against a running server, both the compiled `falcon`
//! binary (adr/0077): sign in as a local account, manage cameras and accounts,
//! export footage, and sign out; and the commands that stay local, on the
//! same server.

#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::io::{Read as _, Write as _};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use falcon_core::{AuthConfig, FalconConfig, KeyVaultConfig, StorageBackendConfig};
use futures::FutureExt as _;
use serde_json::Value;
use testkit::{ConfigBuilder, HeldPort, ServerProcess};

const EXE: &str = env!("CARGO_BIN_EXE_falcon");
const WAIT: Duration = Duration::from_secs(60);
const PASSWORD: &str = "correct horse battery";

/// Poll `done` until it holds.
async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// What a command printed, once it succeeded.
fn ok(output: &Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// Why a command failed.
fn refused(output: &Output) -> String {
    assert!(!output.status.success(), "{output:?}");
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// `command` with `input` piped to it.
fn piped(command: &mut Command, input: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    child.wait_with_output().unwrap()
}

/// A terminal with nobody but the test at it.
struct Terminal {
    keyboard: std::fs::File,
    screen: std::fs::File,
}

impl Terminal {
    fn open() -> Self {
        use rustix::fs::{Mode, OFlags};
        use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
        // Never the controlling terminal of the test.
        let keyboard = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
        grantpt(&keyboard).unwrap();
        unlockpt(&keyboard).unwrap();
        let name = ptsname(&keyboard, Vec::new()).unwrap();
        let screen = rustix::fs::open(name, OFlags::RDWR | OFlags::NOCTTY, Mode::empty()).unwrap();
        Self {
            keyboard: keyboard.into(),
            screen: screen.into(),
        }
    }

    /// Whether what is typed shows.
    fn echoes(&self) -> bool {
        rustix::termios::tcgetattr(&self.screen)
            .unwrap()
            .local_modes
            .contains(rustix::termios::LocalModes::ECHO)
    }

    /// `command` with `line` typed at its password prompt.
    fn typed(&mut self, command: &mut Command, line: &str) -> Output {
        let mut child = command
            .stdin(self.screen.try_clone().unwrap())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut prompt = [0; b"Password: ".len()];
        let stderr = child.stderr.as_mut().unwrap();
        stderr.read_exact(&mut prompt).unwrap();
        assert_eq!(&prompt, b"Password: ");
        assert!(!self.echoes(), "a password is never typed visibly");
        writeln!(self.keyboard, "{line}").unwrap();
        child.wait_with_output().unwrap()
    }
}

/// A server with an admin account, `root`, killed when the test ends.
struct Site {
    dir: tempfile::TempDir,
    settings: FalconConfig,
    config: PathBuf,
    /// Where it serves, once it does.
    base: String,
    server: Option<ServerProcess>,
}

impl Site {
    async fn start() -> Self {
        let mut site = Self::at("127.0.0.1:0");
        site.serve().await;
        site
    }

    /// A server that will listen on `bind`, not started yet.
    fn at(bind: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("master.key"), [42; 32]).unwrap();
        let mut config = ConfigBuilder::in_memory()
            .bind(bind)
            .storage_filesystem(dir.path().join("segments"))
            .database_url(format!(
                "sqlite://{}?mode=rwc",
                dir.path().join("falcon.sqlite").display()
            ))
            .build();
        // Local accounts, no issuer.
        config.auth = AuthConfig::default();
        config.storage.chunk_duration = Duration::from_secs(2);
        config.storage.encryption.enabled = true;
        config.storage.replicas = vec![StorageBackendConfig::Filesystem {
            root: dir.path().join("replica"),
        }];
        let site = Self {
            config: dir.path().join("falcon.toml"),
            dir,
            settings: config,
            base: String::new(),
            server: None,
        };
        site.configure("master.key");
        ok(&site
            .local(&["admin", "create", "root", "--password-env", "ROOT_PASSWORD"])
            .output()
            .unwrap());
        site
    }

    async fn serve(&mut self) {
        let log = self.dir.path().join("falcon.log");
        let server = ServerProcess::spawn(&self.local(&["serve"]), log);
        let address = self.server.insert(server).listening().await;
        self.base = format!("http://{address}");
    }

    fn stop(&mut self) {
        self.server = None;
    }

    /// Write the server's configuration, its master key in `key`.
    fn configure(&self, key: &str) {
        let mut config = self.settings.clone();
        config.storage.encryption.key_vault = KeyVaultConfig::File {
            path: self.dir.path().join(key),
        };
        std::fs::write(&self.config, toml::to_string(&config).unwrap()).unwrap();
    }

    /// `falcon` on the server's own machine, with its configuration.
    fn local(&self, args: &[&str]) -> Command {
        let mut command = Command::new(EXE);
        command
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .env("ROOT_PASSWORD", PASSWORD);
        command
    }

    /// `falcon` as `who` runs it elsewhere: no configuration, a home of
    /// their own.
    fn remote(&self, who: &str, args: &[&str]) -> Output {
        self.remotely(who, args).output().unwrap()
    }

    fn remotely(&self, who: &str, args: &[&str]) -> Command {
        let mut command = Command::new(EXE);
        command
            .args(args)
            .env("XDG_CONFIG_HOME", self.home(who))
            .env("ROOT_PASSWORD", PASSWORD)
            .env("OTHER_PASSWORD", "another long secret")
            .env("CAMERA_PASSWORD", "camera-secret")
            .stdin(Stdio::null());
        command
    }

    fn json(&self, who: &str, args: &[&str]) -> Value {
        let text = ok(&self.remote(who, &[args, &["--json"]].concat()));
        serde_json::from_str(&text).unwrap()
    }

    fn login(&self, who: &str, username: &str, password_env: &str) -> Output {
        self.remote(
            who,
            &[
                "login",
                username,
                "--server",
                &self.base,
                "--password-env",
                password_env,
            ],
        )
    }

    fn home(&self, who: &str) -> PathBuf {
        self.dir.path().join("home").join(who)
    }
}

/// Issue #145: another server on the port, answering `/livez` as this one
/// would, is not taken for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_for_a_server_is_not_satisfied_by_another() {
    let foreign = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let taken = foreign.local_addr().unwrap().to_string();
    let live = axum::Router::new().route("/livez", axum::routing::get(async || "ok"));
    tokio::spawn(async move { axum::serve(foreign, live).await });
    let livez = reqwest::get(format!("http://{taken}/livez")).await.unwrap();
    assert_eq!(livez.status(), 200);

    let mut site = Site::at(&taken);
    let waited = AssertUnwindSafe(site.serve()).catch_unwind().await;
    let refused = waited.expect_err("the wait took the other server for its own");
    let refused = refused.downcast_ref::<String>().unwrap();
    assert!(refused.contains("the server exited"), "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_opens_with_login_and_ends_with_logout() {
    let site = Site::start().await;
    let session = site.home("admin").join("falcon/session.json");

    let error = refused(&site.remote("admin", &["cameras", "list"]));
    assert!(error.contains("falcon login"), "{error}");
    let error = refused(&site.login("admin", "root", "OTHER_PASSWORD"));
    assert!(error.contains("401"), "{error}");
    assert!(!session.exists(), "a refused sign-in saves nothing");

    let signed_in = ok(&site.login("admin", "root", "ROOT_PASSWORD"));
    assert!(signed_in.contains("as root (admin)"), "{signed_in}");
    let saved: Value = serde_json::from_slice(&std::fs::read(&session).unwrap()).unwrap();
    let token = saved["token"].as_str().unwrap();
    assert!(!signed_in.contains(token), "the token is not printed");
    ok(&site.remote("admin", &["cameras", "list"]));

    // Signing in again is to the same server unless another is named.
    let again = ["login", "root", "--password-env", "ROOT_PASSWORD"];
    let error = refused(&site.remote("stranger", &again));
    assert!(error.contains("--server"), "{error}");
    let signed_in = ok(&site.remote("admin", &again));
    assert!(signed_in.contains(&site.base), "{signed_in}");
    let renewed: Value = serde_json::from_slice(&std::fs::read(&session).unwrap()).unwrap();
    assert_eq!(renewed["server"], saved["server"]);
    assert_ne!(renewed["token"], saved["token"]);
    let token = renewed["token"].as_str().unwrap();

    // The same token by name of a variable, on a machine never signed in.
    let by_token = Command::new(EXE)
        .args(["cameras", "list", "--server", &site.base])
        .args(["--token-env", "MY_TOKEN"])
        .env("XDG_CONFIG_HOME", site.home("script"))
        .env("MY_TOKEN", token)
        .output()
        .unwrap();
    ok(&by_token);
    assert!(!site.home("script").exists(), "it saves nothing");

    ok(&site.remote("admin", &["logout"]));
    assert!(!session.exists());
    let ended = Command::new(EXE)
        .args(["cameras", "list", "--server", &site.base])
        .args(["--token-env", "MY_TOKEN"])
        .env("MY_TOKEN", token)
        .output()
        .unwrap();
    let error = refused(&ended);
    assert!(error.contains("401"), "the server ended it: {error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_password_is_the_first_line_piped_in() {
    let site = Site::start().await;
    let login = ["login", "root", "--server", &site.base];
    let input = format!("{PASSWORD}\r\nmore\n");
    ok(&piped(&mut site.remotely("admin", &login), &input));

    let create = ["users", "create", "guest", "--role", "viewer"];
    let input = "another long secret\n";
    ok(&piped(&mut site.remotely("admin", &create), input));
    ok(&site.login("guest", "guest", "OTHER_PASSWORD"));
    let create = ["admin", "create", "second"];
    ok(&piped(&mut site.local(&create), input));
    ok(&site.login("second", "second", "OTHER_PASSWORD"));

    for empty in ["", "\n"] {
        let error = refused(&piped(&mut site.remotely("admin", &login), empty));
        assert!(error.contains("no password was given"), "{error}");
        let create = ["admin", "create", "third"];
        let error = refused(&piped(&mut site.local(&create), empty));
        assert!(error.contains("no password was given"), "{error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_password_typed_at_a_terminal_is_hidden() {
    let site = Site::start().await;
    let mut terminal = Terminal::open();
    assert!(terminal.echoes());
    let login = ["login", "root", "--server", &site.base];
    ok(&terminal.typed(&mut site.remotely("admin", &login), PASSWORD));
    assert!(terminal.echoes(), "echo is back on");
    let error = refused(&terminal.typed(&mut site.remotely("admin", &login), ""));
    assert!(error.contains("no password was given"), "{error}");
    assert!(terminal.echoes(), "echo is back on after a refusal");

    let typed = "another long secret";
    let create = ["users", "create", "guest", "--role", "viewer"];
    ok(&terminal.typed(&mut site.remotely("admin", &create), typed));
    ok(&site.login("guest", "guest", "OTHER_PASSWORD"));
    ok(&terminal.typed(&mut site.local(&["admin", "create", "second"]), typed));
    ok(&site.login("second", "second", "OTHER_PASSWORD"));

    // Without `stty` nothing hides it, so it is not asked for.
    let blind = site
        .remotely("admin", &login)
        .env("PATH", site.dir.path().join("empty"))
        .stdin(terminal.screen.try_clone().unwrap())
        .output()
        .unwrap();
    let error = refused(&blind);
    assert!(error.contains("--password-env"), "{error}");
    assert!(!error.contains("Password: "), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cameras_are_added_changed_and_removed() {
    let site = Site::start().await;
    ok(&site.login("admin", "root", "ROOT_PASSWORD"));
    let url = "synthetic://front/stream?fps=30&keyframe_every=5";
    ok(&site.remote(
        "admin",
        &[
            "cameras",
            "add",
            "Front",
            url,
            "--username",
            "viewer",
            "--password-env",
            "CAMERA_PASSWORD",
            "--motion-cooldown-seconds",
            "7",
        ],
    ));
    let invalid = refused(&site.remote("admin", &["cameras", "add", "Back", "ftp://back"]));
    assert!(invalid.contains("the server answered 4"), "{invalid}");

    let shown = site.json("admin", &["cameras", "show", "Front"]);
    assert_eq!(shown["url"], url);
    assert_eq!(shown["has_credentials"], true);
    assert_eq!(shown["settings"]["motion_cooldown_seconds"], 7.0);
    let text = ok(&site.remote("admin", &["cameras", "show", "Front"]));
    assert!(
        text.contains("settings.motion_cooldown_seconds: 7"),
        "{text}"
    );
    assert!(!text.contains("camera-secret"));

    let unchanged = refused(&site.remote("admin", &["cameras", "update", "Front"]));
    assert!(unchanged.contains("nothing to change"), "{unchanged}");
    let changed = site.json(
        "admin",
        &[
            "cameras",
            "update",
            "Front",
            "--name",
            "Front door",
            "--detection-enabled",
            "false",
            "--clear-credentials",
        ],
    );
    assert_eq!(changed["id"], shown["id"]);
    assert_eq!(changed["name"], "Front door");
    assert_eq!(changed["has_credentials"], false);
    assert_eq!(changed["settings"]["detection_enabled"], false);
    assert_eq!(changed["settings"]["motion_cooldown_seconds"], 7.0);

    let listed = ok(&site.remote("admin", &["cameras", "list"]));
    let id = shown["id"].as_str().unwrap();
    assert!(
        listed.contains("Front door") && listed.contains(id),
        "{listed}"
    );
    let error = refused(&site.remote("admin", &["cameras", "show", "Front"]));
    assert!(error.contains("no camera is named 'Front'"), "{error}");

    // The name is taken until the camera is gone or renamed.
    ok(&site.remote("admin", &["cameras", "add", "Back", url]));
    for taking in [
        &["cameras", "add", "Front door", url][..],
        &["cameras", "update", "Back", "--name", "Front door"],
    ] {
        let error = refused(&site.remote("admin", taking));
        assert!(
            error.contains("another camera is named \"Front door\""),
            "{error}"
        );
    }
    ok(&site.remote("admin", &["cameras", "remove", "Back", "--yes"]));

    // Its footage goes with it, so removing asks to be told.
    let error = refused(&site.remote("admin", &["cameras", "remove", id]));
    assert!(error.contains("--yes"), "{error}");
    ok(&site.remote("admin", &["cameras", "remove", id, "--yes"]));
    assert_eq!(
        site.json("admin", &["cameras", "list"]),
        serde_json::json!([])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accounts_are_managed_and_see_the_cameras_they_are_granted() {
    let site = Site::start().await;
    ok(&site.login("admin", "root", "ROOT_PASSWORD"));
    for name in ["Front", "Back"] {
        let url = "synthetic://front/stream?fps=5&keyframe_every=5";
        ok(&site.remote("admin", &["cameras", "add", name, url]));
    }
    let created = ok(&site.remote(
        "admin",
        &[
            "users",
            "create",
            "Guest",
            "--role",
            "viewer",
            "--password-env",
            "OTHER_PASSWORD",
        ],
    ));
    assert!(created.contains("created viewer 'guest'"), "{created}");
    ok(&site.login("guest", "guest", "OTHER_PASSWORD"));

    let seen = || -> Vec<String> {
        let cameras = site.json("guest", &["cameras", "list"]);
        let cameras = cameras.as_array().unwrap().iter();
        cameras
            .map(|c| c["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert!(seen().is_empty());
    ok(&site.remote("admin", &["users", "grant", "guest", "Front"]));
    ok(&site.remote("admin", &["users", "grant", "Guest", "Back", "Front"]));
    assert_eq!(seen(), ["Back", "Front"], "a grant adds to the last");
    ok(&site.remote("admin", &["users", "revoke", "guest", "Back"]));
    assert_eq!(seen(), ["Front"]);
    let front = site.json("guest", &["cameras", "show", "Front"]);
    let shown = ok(&site.remote("admin", &["users", "show", "guest"]));
    assert!(shown.contains(front["id"].as_str().unwrap()), "{shown}");

    // The server holds the caller to its role.
    let error = refused(&site.remote("guest", &["users", "list"]));
    assert!(error.contains("403"), "{error}");
    let changed = site.json(
        "admin",
        &[
            "users",
            "update",
            "guest",
            "--role",
            "admin",
            "--display-name",
            "Guest",
        ],
    );
    assert_eq!(changed["role"], "admin");
    assert_eq!(changed["display_name"], "Guest");
    let listed = ok(&site.remote("guest", &["users", "list"]));
    assert!(
        listed.contains("root") && listed.contains("guest"),
        "{listed}"
    );

    // A new password signs the account out and replaces the old one.
    let update = ["users", "update", "guest", "--password-env"];
    let error = refused(&site.remote("admin", &[update.as_slice(), &["UNSET_X"]].concat()));
    assert!(error.contains("new password"), "{error}");
    ok(&site.remote("admin", &[update.as_slice(), &["ROOT_PASSWORD"]].concat()));
    refused(&site.remote("guest", &["users", "list"]));
    refused(&site.login("guest", "guest", "OTHER_PASSWORD"));
    ok(&site.login("guest", "guest", "ROOT_PASSWORD"));

    ok(&site.remote("admin", &["users", "sign-out", "guest"]));
    let error = refused(&site.remote("guest", &["cameras", "list"]));
    assert!(error.contains("falcon login"), "{error}");
    ok(&site.remote("admin", &["users", "update", "guest", "--disabled", "true"]));
    refused(&site.login("guest", "guest", "ROOT_PASSWORD"));
    ok(&site.remote("admin", &["users", "delete", "guest"]));
    let error = refused(&site.remote("admin", &["users", "show", "guest"]));
    assert!(error.contains("no account is named"), "{error}");
    let error = refused(&site.remote("admin", &["users", "delete", "root"]));
    assert!(error.contains("the server answered 4"), "{error}");
}

/// Whether `file` starts as an MP4 does.
fn is_mp4(file: &std::path::Path) -> bool {
    std::fs::read(file).unwrap().get(4..8) == Some(b"ftyp".as_slice())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn footage_is_exported_and_outlives_a_key_rotated_beside_it() {
    // The session is with this address, which the restart below keeps.
    let port = HeldPort::new();
    let mut site = Site::at(&port.address().to_string());
    site.serve().await;
    ok(&site.login("admin", "root", "ROOT_PASSWORD"));
    let url = "synthetic://front/stream?fps=10&keyframe_every=5";
    ok(&site.remote("admin", &["cameras", "add", "Front", url]));
    let from = jiff::Timestamp::now().to_string();
    let to = (jiff::Timestamp::now() + Duration::from_secs(3600)).to_string();
    let range = ["--from", from.as_str(), "--to", to.as_str()];
    let clip = site.dir.path().join("clip.mp4");
    let clip = clip.to_str().unwrap();

    // Nothing is exported from before there is footage.
    let create = [&["export", "create", "Front"], range.as_slice()].concat();
    let to_file = [create.as_slice(), &["--output", clip]].concat();
    until("footage to export", async || {
        site.remote("admin", &to_file).status.success()
    })
    .await;
    assert!(is_mp4(clip.as_ref()));
    let error = refused(&site.remote("admin", &to_file));
    assert!(error.contains("--force"), "{error}");

    // A job that fails: the server's reason, and no file.
    let missing = site.dir.path().join("missing.mp4");
    let to_missing = ["--output", missing.to_str().unwrap()];
    let before = [
        "--from",
        "2020-01-01T00:00:00Z",
        "--to",
        "2020-01-01T00:10:00Z",
    ];
    let empty = [&["export", "create", "Front"], before.as_slice()].concat();
    let error = refused(&site.remote("admin", &[empty.as_slice(), &to_missing].concat()));
    assert!(error.contains("failed: no footage in the range"), "{error}");
    let job = site.json("admin", &empty);
    let download = ["export", "download", job["id"].as_str().unwrap()];
    let error = refused(&site.remote("admin", &[download.as_slice(), &to_missing].concat()));
    assert!(error.contains("failed: no footage in the range"), "{error}");
    assert!(!missing.exists());

    let job = site.json(
        "admin",
        &[create.as_slice(), &["--duration", "60"]].concat(),
    );
    assert_eq!(job["timelapse"]["duration_seconds"], 60, "{job}");

    // In steps: queue a timelapse, then download it over the first.
    let job = site.json("admin", &[create.as_slice(), &["--speed", "2"]].concat());
    assert_eq!(job["timelapse"]["speed"], 2);
    let id = job["id"].as_str().unwrap();
    std::fs::write(clip, "not an mp4").unwrap();
    let download = ["export", "download", id, "--output", clip, "--force"];
    ok(&site.remote("admin", &download));
    assert!(is_mp4(clip.as_ref()));
    let size = std::fs::metadata(clip).unwrap().len();
    assert_eq!(
        site.json("admin", &["export", "show", id])["size_bytes"],
        size
    );
    let listed = ok(&site.remote("admin", &["export", "list"]));
    assert!(listed.contains(id) && listed.contains("ready"), "{listed}");
    ok(&site.remote("admin", &["export", "delete", id]));
    let error = refused(&site.remote("admin", &["export", "show", id]));
    assert!(error.contains("404"), "{error}");

    // The local commands: `backup verify` beside the running server, and
    // `keys rotate` between two runs of it.
    until("the replica to be complete", async || {
        let verify = site.local(&["backup", "verify"]).output().unwrap();
        verify.status.success()
    })
    .await;
    site.stop();
    std::fs::write(site.dir.path().join("newer.key"), [7; 32]).unwrap();
    site.configure("newer.key");
    let old = site.dir.path().join("master.key");
    let rotated = site
        .local(&["keys", "rotate", "--old-key-file", old.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(ok(&rotated).contains("re-wrapped"), "{rotated:?}");
    std::fs::remove_file(old).unwrap();
    site.serve().await;

    // The session outlives the restart, and footage sealed before opens.
    let to_file = [to_file.as_slice(), &["--force"]].concat();
    ok(&site.remote("admin", &to_file));
    assert!(is_mp4(clip.as_ref()));
}

/// A file of `tests/fixtures/tls`.
fn certificate(name: &str) -> String {
    format!("{}/tests/fixtures/tls/{name}", env!("CARGO_MANIFEST_DIR"))
}

/// An edge in front of `server` that turns away whoever presents no
/// certificate of the test CA. Returns its address.
async fn edge(server: &str) -> String {
    use tokio_rustls::rustls::pki_types::pem::PemObject as _;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use tokio_rustls::rustls::server::WebPkiClientVerifier;
    use tokio_rustls::rustls::{RootCertStore, ServerConfig, crypto::aws_lc_rs};

    let load = |name| CertificateDer::from_pem_file(certificate(name)).unwrap();
    let provider = std::sync::Arc::new(aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    roots.add(load("ca.pem")).unwrap();
    let verifier = WebPkiClientVerifier::builder_with_provider(roots.into(), provider.clone())
        .build()
        .unwrap();
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![load("server.pem")],
            PrivateKeyDer::from_pem_file(certificate("server.key")).unwrap(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("https://{}", listener.local_addr().unwrap());
    let server = server.trim_start_matches("http://").to_owned();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (acceptor, server) = (acceptor.clone(), server.clone());
            tokio::spawn(async move {
                if let Ok(mut inside) = acceptor.accept(stream).await {
                    let mut outside = tokio::net::TcpStream::connect(server).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut inside, &mut outside).await;
                }
            });
        }
    });
    address
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_certificate_opens_an_edge_that_asks_for_one() {
    let site = Site::start().await;
    let edge = edge(&site.base).await;
    let login = [
        "login",
        "root",
        "--server",
        &edge,
        "--password-env",
        "ROOT_PASSWORD",
    ];
    let (ca, cert, key) = (
        certificate("ca.pem"),
        certificate("client.pem"),
        certificate("client.key"),
    );
    let trusting = ["--ca-cert", &ca];
    let presenting = ["--client-cert", &cert, "--client-key", &key];

    // The edge's own certificate is not trusted, then the CLI has none.
    let error = refused(&site.remote("admin", &[&login[..], &presenting].concat()));
    assert!(error.contains("certificate"), "{error}");
    let error = refused(&site.remote("admin", &[&login[..], &trusting].concat()));
    assert!(error.contains("cannot reach the server"), "{error}");

    ok(&site.remote("admin", &[&login[..], &trusting, &presenting].concat()));
    // The session remembers the files, from any directory, and not the key.
    let away = site
        .remotely("admin", &["cameras", "list"])
        .current_dir(site.dir.path())
        .output()
        .unwrap();
    ok(&away);
    let session = site.home("admin").join("falcon/session.json");
    let saved = std::fs::read_to_string(&session).unwrap();
    assert!(saved.contains("client.key") && !saved.contains("BEGIN"));
    ok(&site.remote("admin", &["logout"]));
}
