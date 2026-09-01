//! `falcon discover`: find ONVIF devices on the local network and, with
//! credentials, turn them into ready-to-paste camera configuration
//! (server/runtime.md, stream/onvif.md).
//!
//! Falcon has spoken WS-Discovery since S74 — `falcon_stream::onvif::discovery`
//! is a complete SOAP-over-UDP probe — but nothing called it: no CLI, no
//! API, no wiring. An operator adding a camera had to find its IP by other
//! means and hand-write an RTSP URL, which is exactly the step this removes.
//!
//! Two levels of answer, because they need different privileges:
//!
//! - **Without credentials**, the probe reports what devices advertise
//!   about themselves. That is all WS-Discovery carries, and it is enough
//!   to learn a device exists and where its device service lives.
//! - **With credentials**, each device is asked for its identity
//!   (`GetDeviceInformation`), its profiles (`GetProfiles`), and the RTSP
//!   URI of its first profile (`GetStreamUri`) — the three calls that turn
//!   "something is at 192.0.2.10" into a config block that works when
//!   pasted. Nearly every camera refuses these unauthenticated, which is
//!   why `--toml` requires credentials rather than emitting a template.

// Discovery output is the point of the subcommand: the listing and the TOML
// go to stdout, diagnostics to stderr (server/runtime.md A3).
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::io::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use eyre::{Result, WrapErr as _, bail};
use falcon_stream::{DiscoveredDevice, OnvifClient, OnvifError, discovery};
use url::Url;

use crate::cli::DiscoverArgs;

/// Per-device ONVIF request deadline once discovery has found it.
const DEVICE_TIMEOUT: Duration = Duration::from_secs(5);

/// What a directed `--target` means when the operator gives a bare host.
const DEFAULT_DISCOVERY_PORT: u16 = 3702;

/// Everything resolved about one device, as far as privileges allowed.
struct Resolved {
    device: DiscoveredDevice,
    manufacturer: Option<String>,
    model: Option<String>,
    /// The RTSP URI of the first profile, when credentials let us ask.
    stream_uri: Option<Url>,
    /// Why enrichment stopped, when it did. Reported rather than swallowed:
    /// "authentication failed" and "no route to device" call for very
    /// different next steps from the operator.
    error: Option<String>,
}

pub(crate) fn run(args: DiscoverArgs) -> Result<()> {
    if args.toml && args.onvif_user.is_none() {
        bail!(
            "--toml needs --onvif-user and --onvif-password-env: without credentials the stream \
             URI cannot be resolved, and a config block with a placeholder URL is a template, \
             not something that works when pasted"
        );
    }
    let password =
        match &args.onvif_password_env {
            Some(var) => Some(std::env::var(var).wrap_err_with(|| {
                format!("ONVIF password environment variable `{var}` is not set")
            })?),
            None => None,
        };
    let target = args.target.as_deref().map(parse_target).transpose()?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let devices = runtime.block_on(probe(target, Duration::from_secs(args.timeout)))?;

    if devices.is_empty() {
        eprintln!(
            "discover: no devices answered in {}s.\n\
             WS-Discovery is multicast, so this is expected when the camera is on another \
             subnet or VLAN, when the switch does not forward IGMP, or when the host has \
             multiple interfaces and the probe left on the wrong one. Try `--target <host>` \
             for a directed probe.",
            args.timeout
        );
        return Ok(());
    }

    let resolved = runtime.block_on(resolve_all(
        devices,
        args.onvif_user.as_deref(),
        password.as_deref(),
    ));

    let mut out = std::io::stdout().lock();
    if args.toml {
        write_toml(&mut out, &resolved)?;
    } else {
        write_listing(&mut out, &resolved)?;
    }
    out.flush()?;
    Ok(())
}

/// `host` or `host:port`; a bare host takes the WS-Discovery port.
fn parse_target(raw: &str) -> Result<SocketAddr> {
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    let with_port = format!("{raw}:{DEFAULT_DISCOVERY_PORT}");
    with_port
        .parse::<SocketAddr>()
        .wrap_err_with(|| format!("--target `{raw}` is not a host or host:port address"))
}

async fn probe(
    target: Option<SocketAddr>,
    timeout: Duration,
) -> Result<Vec<DiscoveredDevice>, OnvifError> {
    match target {
        Some(addr) => discovery::probe(addr, timeout).await,
        None => discovery::discover(timeout).await,
    }
}

async fn resolve_all(
    devices: Vec<DiscoveredDevice>,
    user: Option<&str>,
    password: Option<&str>,
) -> Vec<Resolved> {
    let mut out = Vec::with_capacity(devices.len());
    for device in devices {
        out.push(resolve(device, user, password).await);
    }
    out
}

/// Ask one device who it is and how to stream from it.
///
/// Enrichment is best-effort by construction: a device that refuses or
/// times out still appears in the output with what discovery learned. A
/// probe that hid unreachable devices would be worse than useless — the
/// unreachable one is usually the one being looked for.
async fn resolve(device: DiscoveredDevice, user: Option<&str>, password: Option<&str>) -> Resolved {
    let bare = Resolved {
        device,
        manufacturer: None,
        model: None,
        stream_uri: None,
        error: None,
    };
    let (Some(user), Some(password)) = (user, password) else {
        return bare;
    };
    let Some(endpoint) = bare.device.xaddrs.first().cloned() else {
        return Resolved {
            error: Some("device advertised no XAddrs device-service URL".to_owned()),
            ..bare
        };
    };

    let client = OnvifClient::new(endpoint)
        .with_credentials(user, password)
        .with_timeout(DEVICE_TIMEOUT);

    let (manufacturer, model) = match client.get_device_information().await {
        Ok(info) => (Some(info.manufacturer), Some(info.model)),
        Err(e) => {
            return Resolved {
                error: Some(format!("GetDeviceInformation failed: {e}")),
                ..bare
            };
        }
    };
    let stream_uri = match client.get_profiles().await {
        Ok(profiles) => match profiles.first() {
            Some(profile) => match client.get_stream_uri(&profile.token).await {
                Ok(uri) => Some(uri),
                Err(e) => {
                    return Resolved {
                        manufacturer,
                        model,
                        error: Some(format!("GetStreamUri failed: {e}")),
                        ..bare
                    };
                }
            },
            None => {
                return Resolved {
                    manufacturer,
                    model,
                    error: Some("device reports no media profiles".to_owned()),
                    ..bare
                };
            }
        },
        Err(e) => {
            return Resolved {
                manufacturer,
                model,
                error: Some(format!("GetProfiles failed: {e}")),
                ..bare
            };
        }
    };

    Resolved {
        manufacturer,
        model,
        stream_uri,
        error: None,
        ..bare
    }
}

fn write_listing(out: &mut impl std::io::Write, devices: &[Resolved]) -> Result<()> {
    writeln!(out, "{} device(s) answered:\n", devices.len())?;
    for (i, r) in devices.iter().enumerate() {
        let name = match (&r.manufacturer, &r.model) {
            (Some(mfr), Some(model)) => format!("{mfr} {model}"),
            _ => "(identity needs credentials)".to_owned(),
        };
        writeln!(out, "{}. {name}", i + 1)?;
        writeln!(out, "   from      {}", r.device.from)?;
        for xaddr in &r.device.xaddrs {
            writeln!(out, "   device    {xaddr}")?;
        }
        match &r.stream_uri {
            Some(uri) => writeln!(out, "   stream    {}", redact_credentials(uri))?,
            None => writeln!(out, "   stream    (needs credentials)")?,
        }
        if !r.device.scopes.is_empty() {
            writeln!(out, "   scopes    {}", r.device.scopes.join(" "))?;
        }
        if let Some(err) = &r.error {
            writeln!(out, "   note      {err}")?;
        }
        writeln!(out)?;
    }
    if devices.iter().all(|r| r.stream_uri.is_none()) {
        writeln!(
            out,
            "Pass --onvif-user and --onvif-password-env to resolve stream URIs, then --toml \
             to emit config blocks."
        )?;
    }
    Ok(())
}

/// Emit `[cameras.<label>]` blocks for every device whose stream URI
/// resolved. Devices that did not resolve are reported on stderr rather
/// than emitted as commented-out stubs: a config file is either pasteable
/// or it is not, and half a block invites editing it into something
/// untested.
fn write_toml(out: &mut impl std::io::Write, devices: &[Resolved]) -> Result<()> {
    let mut emitted = 0usize;
    for (i, r) in devices.iter().enumerate() {
        let Some(uri) = &r.stream_uri else {
            eprintln!(
                "discover: skipping {} — {}",
                r.device.from,
                r.error.as_deref().unwrap_or("no stream URI resolved")
            );
            continue;
        };
        let label = label_for(r, i);
        writeln!(out, "[cameras.{label}]")?;
        if let (Some(mfr), Some(model)) = (&r.manufacturer, &r.model) {
            writeln!(out, "name = \"{}\"", escape(&format!("{mfr} {model}")))?;
        }
        writeln!(
            out,
            "url = \"{}\"",
            escape(redact_credentials(uri).as_str())
        )?;
        if let Some(device_url) = r.device.xaddrs.first() {
            writeln!(out, "onvif_url = \"{}\"", escape(device_url.as_str()))?;
        }
        writeln!(out)?;
        emitted += 1;
    }
    if emitted == 0 {
        eprintln!("discover: no device produced a usable config block");
    } else {
        eprintln!(
            "discover: {emitted} block(s) written. Credentials are NOT included -- set them \
             per docs/configuration.md before starting the server."
        );
    }
    Ok(())
}

/// A stable, readable config label. Manufacturer and model when known,
/// otherwise the address, always lowercased and reduced to config-safe
/// characters.
fn label_for(r: &Resolved, index: usize) -> String {
    let raw = match (&r.manufacturer, &r.model) {
        (Some(mfr), Some(model)) => format!("{mfr}-{model}"),
        _ => r.device.from.ip().to_string(),
    };
    let slug: String = raw
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        format!("camera-{}", index + 1)
    } else {
        slug
    }
}

/// Strip any `user:pass@` a device embedded in the URI it returned. Some
/// cameras answer `GetStreamUri` with credentials inline; printing them
/// would put a password in a terminal scrollback and, with `--toml`, in a
/// config file -- which `configuration.md` D5 keeps out of TOML on purpose.
fn redact_credentials(uri: &Url) -> String {
    if uri.username().is_empty() && uri.password().is_none() {
        return uri.to_string();
    }
    let mut clean = uri.clone();
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    clean.to_string()
}

/// Escape a TOML basic-string value.
fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests;
