//! A `falcon serve` process, and the ports servers under test listen on.
//!
//! A port that was free a moment ago may be another test's by the time a
//! server binds it, and whatever answers there is then taken for that server.
//! So a server binds port 0 ([`ConfigBuilder`](crate::ConfigBuilder)'s
//! default) and [`ServerProcess`] reads the address it got from its own log.
//! Where the address must be known before the server runs, or outlast it, a
//! [`HeldPort`] keeps it.

use std::io::{Read as _, Seek as _, SeekFrom};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use tokio::net::TcpSocket;

/// How long a server may take to listen.
const BOOT_LIMIT: Duration = Duration::from_secs(60);

/// A loopback port that is this value's until it is dropped.
///
/// It is bound but never listened on, with `SO_REUSEADDR`. The kernel gives
/// it to nobody who asks for any port, and refuses connections to it, until a
/// server told to use it listens; Falcon, like most servers, sets
/// `SO_REUSEADDR` too, which is what Linux needs to allow that. The port
/// stays held while that server is restarted.
#[derive(Debug)]
pub struct HeldPort {
    address: SocketAddr,
    _socket: TcpSocket,
}

impl HeldPort {
    /// Hold a port nobody has.
    ///
    /// # Panics
    ///
    /// When there is none.
    #[must_use]
    #[allow(clippy::new_without_default)] // It takes a port from the system.
    pub fn new() -> Self {
        let socket = TcpSocket::new_v4().expect("a socket");
        socket.set_reuseaddr(true).expect("SO_REUSEADDR");
        socket
            .bind((Ipv4Addr::LOCALHOST, 0).into())
            .expect("a free port");
        Self {
            address: socket.local_addr().expect("the port it got"),
            _socket: socket,
        }
    }

    /// Where a server told to use the port listens.
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }
}

/// A server under test, killed without warning when dropped.
#[derive(Debug)]
pub struct ServerProcess {
    /// The process, `falcon` itself.
    pub child: Child,
    log: PathBuf,
    /// Where this process's part of the log starts.
    log_start: u64,
    main: Option<SocketAddr>,
    ops: Option<SocketAddr>,
}

impl ServerProcess {
    /// Run `command`, a `falcon serve`, with its output appended to `log` as
    /// JSON lines.
    ///
    /// On Linux the server also dies with the calling thread, so a test
    /// killed before it can drop this leaves none behind. Call it from the
    /// test's own thread, not from a pool's.
    ///
    /// # Panics
    ///
    /// When the process cannot be started.
    #[must_use]
    pub fn spawn(command: &Command, log: impl Into<PathBuf>) -> Self {
        let log = log.into();
        let output = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&log)
            .expect("the server's log");
        let log_start = output.metadata().expect("the log's size").len();
        let mut command = dying_with_this_thread(command);
        command
            .env("FALCON_OBSERVABILITY__LOG_JSON", "true")
            .stdout(output.try_clone().expect("the log, twice"))
            .stderr(output);
        let child = command
            .spawn()
            .unwrap_or_else(|e| panic!("spawn {command:?}: {e}"));
        Self {
            child,
            log,
            log_start,
            main: None,
            ops: None,
        }
    }

    /// The main listener's address, once it listens. It is the last thing a
    /// server starts, so the server has booted.
    ///
    /// # Panics
    ///
    /// When the server exits first, or takes over a minute.
    pub async fn listening(&mut self) -> SocketAddr {
        if self.main.is_none() {
            self.main = Some(self.reported("starting axum server").await);
        }
        self.main.expect("set above")
    }

    /// The ops listener's address, once it listens: the first thing a server
    /// starts.
    ///
    /// # Panics
    ///
    /// When the server exits first, or takes over a minute.
    pub async fn ops_listening(&mut self) -> SocketAddr {
        if self.ops.is_none() {
            self.ops = Some(self.reported("starting ops server").await);
        }
        self.ops.expect("set above")
    }

    /// The `address` this process logged with `message`.
    async fn reported(&mut self, message: &str) -> SocketAddr {
        let deadline = Instant::now() + BOOT_LIMIT;
        loop {
            // Asked before the log is read, so all it wrote is in there.
            let exited = self.child.try_wait().expect("the server's status");
            let log = self.log();
            if let Some(status) = exited {
                panic!("the server exited: {status}\n{log}");
            }
            if let Some(address) = log.lines().find_map(|line| address_in(line, message)) {
                return address;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for \"{message}\"\n{log}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// What this process logged, and none before it.
    fn log(&self) -> String {
        read_from(&self.log, self.log_start).expect("the server's log")
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_from(path: &Path, start: u64) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The `address` of the log line `line`, if it says `message`.
fn address_in(line: &str, message: &str) -> Option<SocketAddr> {
    let line: serde_json::Value = serde_json::from_str(line).ok()?;
    let fields = line.get("fields")?;
    let said = fields.get("message")?.as_str()?;
    if !said.starts_with(message) {
        return None;
    }
    fields.get("address")?.as_str()?.parse().ok()
}

/// `command`, killed when the thread that spawns it ends. `setpriv` (part of
/// util-linux) asks the kernel for that and becomes the command, so the
/// process is still the command's own.
#[cfg(target_os = "linux")]
fn dying_with_this_thread(command: &Command) -> Command {
    let mut wrapped = Command::new("setpriv");
    wrapped
        .args(["--pdeathsig", "KILL", "--"])
        .arg(command.get_program());
    copy_onto(command, wrapped)
}

#[cfg(not(target_os = "linux"))]
fn dying_with_this_thread(command: &Command) -> Command {
    copy_onto(command, Command::new(command.get_program()))
}

/// `onto` with the arguments, environment and directory of `command`.
fn copy_onto(command: &Command, mut onto: Command) -> Command {
    onto.args(command.get_args());
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => onto.env(name, value),
            None => onto.env_remove(name),
        };
    }
    if let Some(dir) = command.get_current_dir() {
        onto.current_dir(dir);
    }
    onto
}

#[cfg(test)]
mod tests {
    use std::net::{TcpListener, TcpStream};

    use super::*;

    /// A stand-in for a server: a shell running `script`.
    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    /// A shell command that logs `address` as a server does.
    fn logs(address: &str) -> String {
        format!(r#"echo '{{"fields":{{"message":"starting axum server","address":"{address}"}}}}'"#)
    }

    #[test]
    fn a_held_port_refuses_connections_until_a_server_listens_on_it() {
        let port = HeldPort::new();
        let refused = TcpStream::connect(port.address()).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
        // Twice, as across a restart. A listener of std sets SO_REUSEADDR.
        for _ in 0..2 {
            let server = TcpListener::bind(port.address()).unwrap();
            TcpStream::connect(port.address()).unwrap();
            drop(server);
        }
    }

    #[tokio::test]
    async fn a_server_is_found_by_what_it_logged_and_not_by_the_run_before() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("server.log");
        let first = shell(&format!("{}; exec sleep 60", logs("127.0.0.1:1111")));
        let mut first = ServerProcess::spawn(&first, &log);
        assert_eq!(first.listening().await.port(), 1111);
        drop(first);

        let second = format!(
            "echo not JSON; sleep 0.2; {}; exec sleep 60",
            logs("127.0.0.1:2222")
        );
        let mut second = ServerProcess::spawn(&shell(&second), &log);
        assert_eq!(second.listening().await.port(), 2222);
    }

    #[tokio::test]
    #[should_panic(expected = "port taken")]
    async fn a_server_that_exits_is_not_waited_for_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let failing = shell("echo port taken >&2; exit 1");
        let mut server = ServerProcess::spawn(&failing, dir.path().join("server.log"));
        server.listening().await;
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_server_dies_with_the_test_that_never_dropped_it() {
        use std::os::unix::process::ExitStatusExt as _;

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("server.log");
        let started = std::thread::spawn(move || {
            let server = ServerProcess::spawn(&shell("echo up; exec sleep 60"), &log);
            // `setpriv` has become the shell, and asked before it did.
            while !server.log().contains("up") {
                std::thread::sleep(Duration::from_millis(10));
            }
            server
        });
        let mut server = started.join().unwrap();
        let status = server.child.wait().unwrap();
        assert_eq!(status.signal(), Some(9), "{status}");
    }
}
