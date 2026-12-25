//! Which addresses a camera may send Falcon to.

use std::net::IpAddr;
use std::time::Duration;

use url::Url;

use crate::onvif::error::OnvifError;

/// Screen a URL the *device* supplied before Falcon sends anything to it.
///
/// ONVIF hands the device three chances to redirect Falcon — the Capabilities
/// XAddrs and the `SubscriptionReference/Address` of a pull point — and
/// WS-BaseNotification legitimately permits the last of these to name a
/// different host, so this cannot be pinned to the configured endpoint
/// without breaking conforming devices ([stream/onvif.md] D9).
///
/// What it does block is the shape that only ever means trouble. Before
/// pull-point events the client ran solely on operator action; it now loops
/// unattended for the process lifetime, which turns a hostile or spoofed
/// camera into a durable POST primitive aimed at whatever Falcon can reach
/// and the camera cannot — the loopback interface of the Falcon host, or a
/// cloud instance's link-local metadata endpoint. Cameras are the least
/// trustworthy devices on a surveillance network and the usual way onto one,
/// so those targets are refused unless the configured device URL already
/// names that same host, and everything else is allowed through.
pub(crate) async fn check_device_supplied_url(
    url: &Url,
    configured: &Url,
    what: &str,
) -> Result<(), OnvifError> {
    check_device_supplied_url_resolving(url, configured, what, resolve_host).await
}

/// How long a device-supplied hostname is given to resolve. `getaddrinfo`
/// runs on a blocking thread that dropping this future does not cancel, and
/// glibc will sit on an unreachable resolver for tens of seconds — long
/// enough for a camera naming a black-holed nameserver to hold up the
/// shutdown drain.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// Every address a host names, or `None` when it names none — a name that
/// does not resolve, or that does not resolve in time.
async fn resolve_host(name: String, port: u16) -> Option<Vec<IpAddr>> {
    let resolved = tokio::time::timeout(RESOLVE_TIMEOUT, tokio::net::lookup_host((name, port)))
        .await
        .ok()?
        .ok()?;
    let addrs: Vec<IpAddr> = resolved.map(|addr| addr.ip()).collect();
    (!addrs.is_empty()).then_some(addrs)
}

/// [`check_device_supplied_url`] with the resolver injected, so the screen
/// can be tested against a name without depending on what DNS says today.
pub(super) async fn check_device_supplied_url_resolving<F, Fut>(
    url: &Url,
    configured: &Url,
    what: &str,
    resolve: F,
) -> Result<(), OnvifError>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = Option<Vec<IpAddr>>>,
{
    if !matches!(url.scheme(), "http" | "https") {
        return Err(OnvifError::Parse(format!(
            "{what} {url} uses scheme {:?}; only http and https are accepted",
            url.scheme()
        )));
    }
    let Some(host) = url.host() else {
        return Err(OnvifError::Parse(format!("{what} {url} has no host")));
    };
    // The camera's own host is already trusted: the operator pointed Falcon
    // at it. An operator who configures a camera behind a loopback tunnel or
    // a local proxy means it, and refusing that would break a deployment
    // Falcon supports to guard against nothing. What is screened below is a
    // device *escalating* off its own address onto a more sensitive one.
    // The camera's own host *and port* are already trusted: the operator
    // pointed Falcon at exactly that endpoint. Matching on host alone would
    // hand a camera configured behind a loopback tunnel every other port on
    // the Falcon host, which is the escalation this screen exists to stop.
    if Some(&host) == configured.host().as_ref()
        && url.port_or_known_default() == configured.port_or_known_default()
    {
        return Ok(());
    }
    let ip = match &host {
        url::Host::Ipv4(v4) => Some(IpAddr::V4(*v4)),
        // An IPv4-mapped v6 literal reaches the v4 address it embeds on a
        // dual-stack host, and `Ipv6Addr::is_loopback` is false for
        // `::ffff:127.0.0.1` — so unwrap the mapping before judging it,
        // rather than letting the longer spelling of loopback through.
        url::Host::Ipv6(v6) => Some(match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(*v6),
        }),
        // `localhost` is loopback by name on every platform Falcon runs on,
        // and is the obvious spelling to reach for — but it is only the
        // obvious one. A name is worth exactly what it resolves to, so every
        // other name is resolved and each address it reaches is judged
        // below. Refusing names outright would break conforming devices,
        // which WS-BaseNotification permits to name another host.
        url::Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            if name == "localhost" || name.ends_with(".localhost") {
                return Err(OnvifError::Parse(format!(
                    "{what} {url} names localhost; a camera must not redirect Falcon at the \
                     host's own network"
                )));
            }
            // Failing closed. An unresolvable name is one Falcon cannot
            // reach anyway, so refusing it costs nothing — and treating "no
            // answer" as "no blocked address" would let a camera pass the
            // screen by having its own nameserver answer this query with
            // SERVFAIL and the connect's query with loopback.
            let Some(addrs) =
                resolve(name.to_owned(), url.port_or_known_default().unwrap_or(80)).await
            else {
                return Err(OnvifError::Parse(format!(
                    "{what} {url} does not resolve; a device-supplied host is screened by \
                     the addresses it names, and one that names none cannot be screened"
                )));
            };
            for ip in addrs {
                if is_blocked(ip) {
                    return Err(blocked_error(url, what, ip));
                }
            }
            None
        }
    };
    if let Some(ip) = ip
        && is_blocked(ip)
    {
        return Err(blocked_error(url, what, ip));
    }
    Ok(())
}

/// Addresses a camera must never be able to point Falcon at: the Falcon
/// host's own loopback, the link-local range that carries cloud metadata
/// endpoints, and the unspecified/broadcast catch-alls.
fn is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn blocked_error(url: &Url, what: &str, ip: IpAddr) -> OnvifError {
    OnvifError::Parse(format!(
        "{what} {url} points at {ip}, which is loopback, link-local, or unspecified; \
         a camera must not redirect Falcon at the host's own network"
    ))
}
