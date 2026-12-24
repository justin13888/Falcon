//! Signing in, and the session the other commands reuse.
//!
//! `falcon login` keeps one session, the last one, in a file only its owner
//! can read: `falcon/session.json` under `$XDG_CONFIG_HOME`, or under
//! `~/.config`. The session is sent only to the server that issued it.

use std::io::{BufRead as _, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use eyre::{Result, WrapErr as _, bail, ensure, eyre};
use falcon_client::types::{LoginRequired, LoginTransportD4c7d773 as Transport};
use falcon_client::{Client, SecretString};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

use super::api::{describe, printable, status};
use super::args::{LoginArgs, RemoteArgs};
use super::block_on;

/// Longest any one request may take, a download apart.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// A session as `falcon login` saves it.
#[derive(Serialize, Deserialize)]
pub(super) struct Session {
    /// The server that issued it.
    pub(super) server: Url,
    /// The bearer token.
    pub(super) token: String,
}

/// Run `falcon login`.
///
/// # Errors
///
/// When no server is known, the password cannot be read, the server refuses
/// the sign-in, or the session cannot be saved.
pub fn login(args: &LoginArgs) -> Result<()> {
    let file = session_file()?;
    let server = match &args.server {
        Some(server) => server.clone(),
        // An unreadable file is about to be replaced.
        None => {
            load(&file)
                .ok()
                .flatten()
                .ok_or_else(|| {
                    eyre!("which server? Pass --server, e.g. https://falcon.example.com")
                })?
                .server
        }
    };
    let client = client(&server)?;
    let password = password(args.password_env.as_deref())?;
    block_on(async {
        let request = falcon_client::types::Login::from(LoginRequired {
            username: args.username.clone(),
            password,
        })
        .with_transport(Transport::Bearer);
        let signed_in = client
            .login(request)
            .await
            .map_err(|e| eyre!("{}", describe(&e)))?
            .into_inner();
        let token = signed_in
            .token
            .into_option()
            .ok_or_else(|| eyre!("the server signed in without returning a session token"))?;
        save(
            &file,
            &Session {
                server: server.clone(),
                token,
            },
        )?;
        println!(
            "signed in to {server} as {} ({})",
            printable(&signed_in.user.username),
            printable(signed_in.user.role.as_str())
        );
        Ok(())
    })
}

/// Run `falcon logout`: end the saved session on its server, then forget it.
///
/// # Errors
///
/// When the server cannot be told, in which case the session is kept so the
/// command can be run again.
pub fn logout() -> Result<()> {
    let file = session_file()?;
    let Some(session) = load(&file)? else {
        println!("not signed in");
        return Ok(());
    };
    let client = client(&session.server)?.with_bearer_auth(SecretString::from(session.token));
    block_on(async {
        match client.logout().await {
            Ok(_) => Ok(()),
            // Expired or revoked: there is nothing left to end.
            Err(e) if status(&e) == Some(401) => Ok(()),
            Err(e) => Err(eyre!(
                "still signed in to {}: {}. Deleting {} forgets the session without ending it",
                session.server,
                describe(&e),
                file.display()
            )),
        }
    })?;
    std::fs::remove_file(&file).wrap_err_with(|| format!("removing {}", file.display()))?;
    println!("signed out of {}", session.server);
    Ok(())
}

/// A client signed in as `args` say.
pub(super) fn connect(args: &RemoteArgs) -> Result<Client> {
    let session = session_file().and_then(|file| load(&file));
    let (server, token) = credential(args, session)?;
    Ok(client(&server)?.with_bearer_auth(SecretString::from(token)))
}

/// The server `args` name and the token to send it. `session` is used, and
/// has to be readable, only where `args` leave something out.
pub(super) fn credential(
    args: &RemoteArgs,
    session: Result<Option<Session>>,
) -> Result<(Url, String)> {
    let Some(var) = &args.token_env else {
        let Session { server, token } = session?.ok_or_else(|| {
            eyre!("not signed in: run `falcon login --server URL USERNAME`, or pass --server and --token-env")
        })?;
        if let Some(wanted) = &args.server {
            ensure!(
                same_server(wanted, &server),
                "signed in to {server}, not {wanted}: run `falcon login --server {wanted} USERNAME`, \
                 or pass --token-env"
            );
        }
        return Ok((server, token));
    };
    let token = std::env::var(var)
        .wrap_err_with(|| format!("--token-env names {var}, which is not set"))?
        .trim()
        .to_owned();
    ensure!(!token.is_empty(), "--token-env names {var}, which is empty");
    let server = match &args.server {
        Some(server) => server.clone(),
        None => {
            session?
                .ok_or_else(|| eyre!("--token-env needs --server when not signed in"))?
                .server
        }
    };
    Ok((server, token))
}

/// Whether two addresses name one server, a trailing slash apart.
fn same_server(a: &Url, b: &Url) -> bool {
    a.as_str().trim_end_matches('/') == b.as_str().trim_end_matches('/')
}

/// An unauthenticated client for `server`.
fn client(server: &Url) -> Result<Client> {
    ensure!(
        matches!(server.scheme(), "http" | "https"),
        "--server must be an http or https URL"
    );
    ensure!(
        server.username().is_empty() && server.password().is_none(),
        "--server must not carry credentials"
    );
    if in_clear(server) {
        eprintln!("warning: {server} is not https: anyone on the way can read what is sent");
    }
    Ok(Client::new(server.as_str())
        .map_err(|e| eyre!("{}", describe(&e)))?
        .with_timeout(Some(REQUEST_TIMEOUT)))
}

/// Whether requests to `server` cross a network unencrypted.
pub(super) fn in_clear(server: &Url) -> bool {
    let loopback = match server.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(name)) => name == "localhost",
        None => false,
    };
    server.scheme() == "http" && !loopback
}

/// Where the session is kept.
fn session_file() -> Result<PathBuf> {
    // The XDG specification has a relative path ignored.
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| std::env::home_dir().map(|home| home.join(".config")))
        .ok_or_else(|| eyre!("no home directory to keep the session in; set XDG_CONFIG_HOME"))?;
    Ok(config.join("falcon").join("session.json"))
}

/// The session `file` holds, if there is one.
pub(super) fn load(file: &Path) -> Result<Option<Session>> {
    let text = match std::fs::read(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).wrap_err_with(|| format!("reading {}", file.display())),
    };
    serde_json::from_slice(&text)
        .map(Some)
        // The parser's message may quote the file, which holds the token.
        .map_err(|_| eyre!("{} is damaged: run `falcon login` again", file.display()))
}

/// Write `session` to `file`, readable by its owner alone, all or nothing.
pub(super) fn save(file: &Path, session: &Session) -> Result<()> {
    let write = || -> Result<()> {
        let dir = file.parent().ok_or_else(|| eyre!("no directory"))?;
        std::fs::create_dir_all(dir)?;
        // `tempfile` creates it with mode 0600.
        let mut staged = tempfile::NamedTempFile::new_in(dir)?;
        staged.write_all(&serde_json::to_vec(session)?)?;
        staged.persist(file)?;
        Ok(())
    };
    write().wrap_err_with(|| format!("saving the session to {}", file.display()))
}

/// The password from `$<env>`, else typed on the terminal with echo off,
/// else the first line of standard input. `falcon admin create` reads its
/// password here too.
///
/// # Errors
///
/// When the variable is not set, when echo cannot be turned off, or when
/// the line is empty.
pub fn password(env: Option<&str>) -> Result<String> {
    if let Some(name) = env {
        return std::env::var(name)
            .wrap_err_with(|| format!("--password-env names {name}, which is not set"));
    }
    let stdin = std::io::stdin();
    let hidden = if stdin.is_terminal() {
        let hidden = HiddenInput::start()?;
        eprint!("Password: ");
        Some(hidden)
    } else {
        None
    };
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    if hidden.is_some() {
        eprintln!();
    }
    read.wrap_err("reading the password")?;
    let password = line.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        bail!("no password was given");
    }
    Ok(password.to_owned())
}

/// The terminal with echo off, until dropped.
struct HiddenInput;

impl HiddenInput {
    /// `stty`, because the standard library cannot turn echo off and one
    /// prompt does not earn a dependency (adr/0031).
    fn start() -> Result<Self> {
        ensure!(
            Self::stty("-echo"),
            "cannot hide what is typed here: pass --password-env, or the password on standard input"
        );
        Ok(Self)
    }

    fn stty(mode: &str) -> bool {
        Command::new("stty")
            .arg(mode)
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

impl Drop for HiddenInput {
    fn drop(&mut self) {
        Self::stty("echo");
    }
}
