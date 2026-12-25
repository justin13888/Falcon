//! Single-binary entrypoint for Falcon.

#![allow(clippy::print_stdout)] // CLI subcommands need to print to stdout.

mod admin;
mod backup;
mod camera_check_backend;
mod camera_registry;
mod cli;
mod cluster;
mod config_import;
mod discovery_backend;
mod event_descriptions;
mod event_search;
mod face_memory;
mod keys;
mod live_path;
mod reconciler;
mod signal;
mod snapshots;
mod stills;
mod store;
mod talk_backend;
mod thumbnail_worker;
mod ui;
mod wiring;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use clap::Parser as _;
use eyre::Result;
use falcon_cli::CameraCommand;
use falcon_core::{FalconConfig, init, init_minimal};

use crate::cli::{Cli, Command, ConfigCommand};

fn main() -> Result<()> {
    color_eyre::install()?;
    let args = Cli::parse();
    match args.command {
        Command::Serve => run_serve(args.config),
        Command::Migrate => run_migrate(args.config),
        Command::ConfigValidate => run_config_validate(args.config),
        Command::Config(ConfigCommand::Import { file }) => {
            config_import::run(args.config.as_deref(), &file)
        }
        Command::GenerateKey => run_generate_key(),
        Command::Keys(command) => keys::run(args.config, command),
        Command::Store(command) => store::run(args.config, &command),
        Command::Backup(command) => backup::run(args.config, &command),
        Command::Healthcheck { url, timeout } => run_healthcheck(args.config, url, timeout),
        Command::Discover(discover_args) => falcon_cli::discover::run(discover_args),
        Command::Camera(camera_args) => match camera_args.command {
            CameraCommand::Doctor(doctor_args) => falcon_cli::doctor::run(doctor_args),
            CameraCommand::Verify(verify_args) => falcon_cli::doctor::run_verify(verify_args),
        },
        Command::Admin(admin_args) => admin::run(args.config, admin_args),
        Command::Login(login_args) => falcon_cli::remote::login(&login_args),
        Command::Logout => falcon_cli::remote::logout(),
        Command::Cameras(cameras_args) => falcon_cli::remote::cameras(cameras_args),
        Command::Users(users_args) => falcon_cli::remote::users(users_args),
        Command::Export(export_args) => falcon_cli::remote::export(export_args),
        Command::Models(models_args) => falcon_cli::models::run(models_args),
    }
}

fn run_serve(config_path: Option<std::path::PathBuf>) -> Result<()> {
    let cfg = FalconConfig::load(config_path.as_deref())?;
    // The runtime is built before observability so that `init` runs inside
    // its context (`Handle::try_current()` succeeds under `enter()`): the
    // OTLP batch exporter spawns its worker onto the ambient Tokio runtime
    // and `init` refuses to install it outside one
    // (core/observability.md A2). Logging is still live for everything
    // wiring does; panics before it are reported by `color_eyre`.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let guard = {
        let _runtime_context = runtime.enter();
        init(&cfg.observability)?
    };
    runtime.block_on(async { wiring::run_server(cfg, guard).await })
}

fn run_migrate(config_path: Option<std::path::PathBuf>) -> Result<()> {
    let cfg = FalconConfig::load(config_path.as_deref())?;
    let _g = init_minimal(&cfg.observability.log_filter)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let pool = falcon_db::Pool::connect(&cfg.database).await?;
        pool.migrate().await?;
        Ok::<(), eyre::Report>(())
    })
}

fn run_config_validate(config_path: Option<std::path::PathBuf>) -> Result<()> {
    let cfg = FalconConfig::load(config_path.as_deref())?;
    // Cameras and runtime settings live in the database (adr/0046); this
    // checks the bootstrap file alone.
    println!("config OK (bind {})", cfg.server.bind);
    Ok(())
}

fn run_generate_key() -> Result<()> {
    let mut buf = [0u8; 32];
    rand::fill(&mut buf);
    println!("{}", B64.encode(buf));
    Ok(())
}

/// Exit status for a failed probe (connection refused, timeout, non-200), as
/// distinct from `1` — the `eyre` exit for usage/configuration errors
/// (server/runtime.md `healthcheck` exit codes).
const HEALTHCHECK_PROBE_FAILED: i32 = 2;

/// One HTTP GET against the server's own `/livez` on the ops listener; the
/// exit status is the result. Writes nothing to stdout and initializes no
/// logging.
fn run_healthcheck(
    config_path: Option<std::path::PathBuf>,
    url: Option<String>,
    timeout_secs: u64,
) -> Result<()> {
    let probe_url = match url {
        Some(raw) => {
            let parsed =
                url::Url::parse(&raw).map_err(|e| eyre::eyre!("malformed --url {raw:?}: {e}"))?;
            eyre::ensure!(
                matches!(parsed.scheme(), "http" | "https"),
                "--url must be http or https, got {:?}",
                parsed.scheme()
            );
            parsed
        }
        // No override: read the same config the running server booted from
        // and derive the probe target from `server.ops_bind`, the listener
        // that is up from the first moment of boot (adr/0076).
        None => {
            let cfg = FalconConfig::load(config_path.as_deref())?;
            liveness_url_from_bind(&cfg.server.ops_bind)?
        }
    };
    // Current-thread runtime, following `migrate`'s precedent
    // (server/runtime.md D2): one short outbound request has no concurrency
    // to exploit, and this command runs every probe interval.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    match runtime.block_on(probe_live(
        probe_url,
        std::time::Duration::from_secs(timeout_secs),
    )) {
        Ok(()) => Ok(()),
        Err(_) => std::process::exit(HEALTHCHECK_PROBE_FAILED),
    }
}

/// GET `url` and demand a 200 inside `timeout` (connect + read combined).
async fn probe_live(url: url::Url, timeout: std::time::Duration) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|e| e.to_string())?;
    match client.get(url).send().await {
        Ok(resp) if resp.status() == reqwest::StatusCode::OK => Ok(()),
        Ok(resp) => Err(format!("non-200 status {}", resp.status())),
        Err(e) => Err(e.to_string()),
    }
}

/// Derive `http://{host}:{port}/livez` from `server.ops_bind`. A wildcard
/// bind host (`0.0.0.0`, `::`, or empty) is not a connectable address, so it
/// is rewritten to the loopback of the same family; the port is used
/// verbatim (server/runtime.md `healthcheck` URL derivation).
fn liveness_url_from_bind(bind: &str) -> Result<url::Url> {
    let (raw_host, raw_port) = bind
        .rsplit_once(':')
        .ok_or_else(|| eyre::eyre!("server.ops_bind {bind:?} has no port"))?;
    let port: u16 = raw_port
        .parse()
        .map_err(|e| eyre::eyre!("server.ops_bind {bind:?} port: {e}"))?;
    // Accept both `[::]:3000` (bracketed) and `:::3000` (bare) IPv6 forms.
    let host = raw_host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(raw_host);
    let probe_host = match host.parse::<std::net::IpAddr>() {
        Ok(ip) if ip.is_unspecified() => match ip {
            std::net::IpAddr::V4(_) => "127.0.0.1".to_string(),
            std::net::IpAddr::V6(_) => "[::1]".to_string(),
        },
        Ok(std::net::IpAddr::V6(v6)) => format!("[{v6}]"),
        Ok(std::net::IpAddr::V4(v4)) => v4.to_string(),
        Err(_) if host.is_empty() => "127.0.0.1".to_string(),
        // A hostname bind is connectable as-is.
        Err(_) => host.to_string(),
    };
    url::Url::parse(&format!("http://{probe_host}:{port}/livez"))
        .map_err(|e| eyre::eyre!("derived probe URL from server.ops_bind {bind:?}: {e}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use std::time::{Duration, Instant};

    use super::{liveness_url_from_bind, probe_live};

    #[test]
    fn wildcard_ipv4_host_rewrites_to_loopback() {
        let url = liveness_url_from_bind("0.0.0.0:3000").unwrap();
        assert_eq!(url.as_str(), "http://127.0.0.1:3000/livez");
    }

    #[test]
    fn wildcard_ipv6_host_rewrites_to_loopback() {
        for bind in ["[::]:3000", ":::3000"] {
            let url = liveness_url_from_bind(bind).unwrap();
            assert_eq!(url.as_str(), "http://[::1]:3000/livez", "bind {bind:?}");
        }
    }

    #[test]
    fn empty_host_rewrites_to_loopback() {
        let url = liveness_url_from_bind(":9000").unwrap();
        assert_eq!(url.as_str(), "http://127.0.0.1:9000/livez");
    }

    #[test]
    fn concrete_hosts_and_port_pass_verbatim() {
        let url = liveness_url_from_bind("127.0.0.1:8081").unwrap();
        assert_eq!(url.as_str(), "http://127.0.0.1:8081/livez");
        let url = liveness_url_from_bind("[2001:db8::1]:8081").unwrap();
        assert_eq!(url.as_str(), "http://[2001:db8::1]:8081/livez");
        let url = liveness_url_from_bind("falcon.internal:3000").unwrap();
        assert_eq!(url.as_str(), "http://falcon.internal:3000/livez");
    }

    #[test]
    fn missing_or_bad_port_is_an_error() {
        assert!(liveness_url_from_bind("0.0.0.0").is_err());
        assert!(liveness_url_from_bind("127.0.0.1:notaport").is_err());
    }

    /// The `--timeout` deadline bounds connect + read together: a listener
    /// that accepts but never answers must fail the probe at the deadline,
    /// not hang (server/runtime.md: a healthcheck that hangs is worse than
    /// one that fails).
    #[tokio::test]
    async fn probe_times_out_against_a_silent_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = url::Url::parse(&format!("http://{addr}/livez")).unwrap();
        let started = Instant::now();
        let result = probe_live(url, Duration::from_millis(300)).await;
        let elapsed = started.elapsed();
        assert!(result.is_err(), "silent listener must fail the probe");
        assert!(
            elapsed >= Duration::from_millis(250),
            "probe gave up before the deadline: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "probe was not bounded by the timeout: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn probe_fails_fast_against_a_closed_port() {
        // Bind and drop to find a port with nothing listening.
        let addr = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let url = url::Url::parse(&format!("http://{addr}/livez")).unwrap();
        let result = probe_live(url, Duration::from_secs(2)).await;
        assert!(result.is_err(), "closed port must fail the probe");
    }
}
